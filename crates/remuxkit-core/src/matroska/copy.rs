use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::ebml::{Child, Header, child, children, read_uint, read_vint, write_master, write_uint};
use super::id::{self, Id};
use super::{Error, Frame, FrameBuf};

/// The input is read and the output written through buffers this big
const BUFFER: usize = 1 << 20;

/// An element read whole past this size is taken for a damaged size
const MAX_READ: u64 = 1 << 28;

/// What the copy changes besides the frames
#[derive(Debug, Clone, Default)]
pub(crate) struct CopyEdits {
    // TODO: the kept tracks in output order, with their numbers and UIDs
    /// The tracks whose blocks are handed out and their frames replaced
    pub(crate) rewritten: Vec<u64>,
}

/// A block of a rewritten track, handed out for its frame to be replaced
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Block<'a> {
    pub(crate) track: u64,
    /// The block's place among its track's blocks, from 0, in file order
    pub(crate) decoded: u64,
    /// Its cluster's Timestamp plus its own, in the segment's ticks
    pub(crate) timestamp: u64,
    pub(crate) frame: Frame<'a>,
}

/// A block handed out and not replaced yet
#[derive(Debug, Clone, Copy)]
struct Handed {
    track: u64,
    decoded: u64,
    /// Where its SimpleBlock or BlockGroup starts in the cluster's data
    at: usize,
}

/// The cluster being walked
struct Cluster {
    header: Header,
    data: Vec<u8>,
    timestamp: u64,
    /// Where the rewritten tracks' blocks still to hand out start in `data`
    blocks: VecDeque<usize>,
    /// The new frames, by where their block starts in `data`
    frames: HashMap<usize, FrameBuf>,
}

/// A Matroska file copied element by element. The blocks of the rewritten
/// tracks are handed out, and their new frames taken back
pub(crate) struct Copier {
    input: BufReader<File>,
    output: BufWriter<File>,
    written: u64,
    /// Where the Segment's header is in the output, to write its size last
    segment_header: u64,
    segment_data: u64,
    /// Where the Segment ends in the input. `None` when it runs to the end
    /// of the file
    segment_end: Option<u64>,
    ended: bool,
    edits: CopyEdits,
    /// The header that ended a cluster of unknown size
    pending: Option<Header>,
    cluster: Option<Cluster>,
    handed: Option<Handed>,
    /// Blocks handed out so far, by track
    decoded: HashMap<u64, u64>,
    /// The last cluster written, header included, for the next PrevSize
    prev_size: Option<u64>,
}

impl Copier {
    pub(crate) fn open(input: &Path, output: &Path, edits: CopyEdits) -> Result<Copier, Error> {
        let mut input = BufReader::with_capacity(BUFFER, File::open(input)?);
        let mut output = BufWriter::with_capacity(BUFFER, File::create(output)?);

        let header = Header::read(&mut input)?
            .filter(|h| h.id == id::EBML)
            .ok_or_else(|| Error::Format("the input is not an EBML file".to_owned()))?;
        let data = read_data(&mut input, header)?;
        let mut head = Vec::new();
        write_ebml_header(&mut head, header, &data)?;

        let segment = Header::read(&mut input)?
            .filter(|h| h.id == id::SEGMENT)
            .ok_or_else(|| Error::Format("no Segment follows the EBML header".to_owned()))?;
        let segment_start = input.stream_position()?;
        let segment_header = head.len() as u64;
        Header::sized_later(id::SEGMENT).write(&mut head);
        output.write_all(&head)?;

        Ok(Copier {
            input,
            output,
            written: head.len() as u64,
            segment_header,
            segment_data: head.len() as u64,
            segment_end: segment.size.map(|size| segment_start + size),
            ended: false,
            edits,
            pending: None,
            cluster: None,
            handed: None,
            decoded: HashMap::new(),
            prev_size: None,
        })
    }

    /// The next block of a rewritten track. `None` at the end of the input
    pub(crate) fn next(&mut self) -> Result<Option<Block<'_>>, Error> {
        // TODO: hold the cluster for a frame that comes late
        if let Some(Handed { track, decoded, .. }) = self.handed {
            return Err(Error::Format(format!(
                "block {decoded} of track {track} was not replaced before the next was asked for"
            )));
        }

        while !self.cluster.as_ref().is_some_and(|c| !c.blocks.is_empty()) {
            if let Some(cluster) = self.cluster.take() {
                self.write_cluster(cluster)?;
            }
            if !self.read_to_cluster()? {
                return Ok(None);
            }
        }

        let cluster = self.cluster.as_mut().expect("the walk stops at a block");
        let at = cluster
            .blocks
            .pop_front()
            .expect("the walk stops at a block");
        let data = block_data(&child(&cluster.data, at)?)?;
        let head = block_head(data)?;
        let decoded = self.decoded.entry(head.track).or_default();
        let block = Block {
            track: head.track,
            decoded: *decoded,
            timestamp: cluster
                .timestamp
                .saturating_add_signed(head.timecode.into()),
            frame: &data[head.length..],
        };
        *decoded += 1;
        self.handed = Some(Handed {
            track: block.track,
            decoded: block.decoded,
            at,
        });

        Ok(Some(block))
    }

    /// The new frame of block `decoded` of track `track`, counted in file
    /// order. A block not handed out, or replaced already, fails
    pub(crate) fn replace(
        &mut self,
        track: u64,
        decoded: u64,
        frame: FrameBuf,
    ) -> Result<(), Error> {
        let Some(handed) = self
            .handed
            .take_if(|h| h.track == track && h.decoded == decoded)
        else {
            return Err(Error::Format(format!(
                "block {decoded} of track {track} was not handed out, or was replaced already"
            )));
        };

        let cluster = self
            .cluster
            .as_mut()
            .expect("a block handed out is in the cluster walked");
        cluster.frames.insert(handed.at, frame);
        Ok(())
    }

    /// Copies what is left, then writes the Segment's size. A block handed
    /// out and not replaced, or one never handed out, fails
    pub(crate) fn finish(mut self) -> Result<(), Error> {
        if let Some(Handed { track, decoded, .. }) = self.handed {
            return Err(Error::Format(format!(
                "block {decoded} of track {track} was never replaced"
            )));
        }
        if let Some(Block { track, decoded, .. }) = self.next()? {
            return Err(Error::Format(format!(
                "block {decoded} of track {track} was never handed out"
            )));
        }

        let mut header = Vec::new();
        let size = self.written - self.segment_data;
        Header::sized_later(id::SEGMENT)
            .resized(size)
            .write(&mut header);
        self.output.seek(SeekFrom::Start(self.segment_header))?;
        self.output.write_all(&header)?;
        self.output.flush()?;

        Ok(())
    }

    /// Copies top-level elements until a cluster is read. `false` at the end
    /// of the Segment
    fn read_to_cluster(&mut self) -> Result<bool, Error> {
        while let Some(header) = self.next_header()? {
            match header.id {
                id::CLUSTER => {
                    self.cluster = Some(self.read_cluster(header)?);
                    return Ok(true);
                }
                id::SEGMENT => {
                    return Err(Error::Format("the file has a second Segment".to_owned()));
                }
                _ => self.copy_element(header)?,
            }
        }

        Ok(false)
    }

    /// The next header inside the Segment. `None` once it ends
    fn next_header(&mut self) -> Result<Option<Header>, Error> {
        if let Some(header) = self.pending.take() {
            return Ok(Some(header));
        }
        if self.ended {
            return Ok(None);
        }

        let at = self.input.stream_position()?;
        if self.segment_end.is_some_and(|end| at >= end) {
            self.ended = true;
            self.after_segment()?;
            return Ok(None);
        }
        let Some(header) = Header::read(&mut self.input)? else {
            if self.segment_end.is_some() {
                return Err(Error::Format("the file ends before its Segment".to_owned()));
            }
            self.ended = true;
            return Ok(None);
        };

        let end = header.size.map(|size| at + header.len() as u64 + size);
        if let (Some(end), Some(segment_end)) = (end, self.segment_end)
            && end > segment_end
        {
            return Err(Error::Format(format!(
                "element {:#x} runs past the Segment",
                header.id
            )));
        }
        Ok(Some(header))
    }

    /// Past a Segment only Voids may follow
    fn after_segment(&mut self) -> Result<(), Error> {
        while let Some(header) = Header::read(&mut self.input)? {
            match (header.id, header.size) {
                (id::VOID, Some(size)) => {
                    let size = i64::try_from(size).map_err(|_| too_large(header.id))?;
                    self.input.seek_relative(size)?;
                }
                (id::SEGMENT, _) => {
                    return Err(Error::Format("the file has a second Segment".to_owned()));
                }
                (id, _) => {
                    return Err(Error::Format(format!(
                        "element {id:#x} follows the Segment"
                    )));
                }
            }
        }

        Ok(())
    }

    fn copy_element(&mut self, header: Header) -> Result<(), Error> {
        let size = header.size.ok_or_else(|| unknown_size(header.id))?;
        let mut bytes = Vec::new();
        header.write(&mut bytes);
        self.write(&bytes)?;

        let copied = io::copy(&mut (&mut self.input).take(size), &mut self.output)?;
        self.written += copied;
        if copied < size {
            return Err(cut_short(header.id));
        }
        Ok(())
    }

    fn read_cluster(&mut self, header: Header) -> Result<Cluster, Error> {
        let data = match header.size {
            Some(_) => read_data(&mut self.input, header)?,
            None => self.read_unsized_cluster()?,
        };

        let mut timestamp = None;
        let mut blocks = VecDeque::new();
        for child in children(&data)? {
            match child.header.id {
                id::TIMESTAMP => timestamp = Some(read_uint(child.data)?),
                id::SIMPLE_BLOCK | id::BLOCK_GROUP => {
                    let head = block_head(block_data(&child)?)?;
                    if !self.edits.rewritten.contains(&head.track) {
                        continue;
                    }
                    // the frames of a laced block are not one access unit
                    if head.flags & 0x06 != 0 {
                        return Err(Error::Format(format!(
                            "a block of track {} is laced",
                            head.track
                        )));
                    }
                    blocks.push_back(child.at);
                }
                _ => {}
            }
        }

        Ok(Cluster {
            header,
            timestamp: timestamp
                .ok_or_else(|| Error::Format("a cluster has no Timestamp".to_owned()))?,
            data,
            blocks,
            frames: HashMap::new(),
        })
    }

    /// The children of a cluster of unknown size, up to the first element
    /// that cannot be one
    fn read_unsized_cluster(&mut self) -> Result<Vec<u8>, Error> {
        let mut data = Vec::new();
        while let Some(header) = self.next_header()? {
            if ends_cluster(header.id) {
                self.pending = Some(header);
                break;
            }
            header.write(&mut data);
            data.extend(read_data(&mut self.input, header)?);
            if data.len() as u64 > MAX_READ {
                return Err(too_large(id::CLUSTER));
            }
        }

        Ok(data)
    }

    /// `cluster` with its new frames, and its Position and PrevSize true
    fn write_cluster(&mut self, cluster: Cluster) -> Result<(), Error> {
        let position = self.written - self.segment_data;
        let mut body = Vec::with_capacity(cluster.data.len());
        let mut crc = false;
        for child in children(&cluster.data)? {
            match (child.header.id, self.prev_size) {
                (id::CRC_32, _) => crc = true,
                (id::POSITION, _) => write_uint_like(&mut body, &child, position),
                (id::PREV_SIZE, Some(size)) => write_uint_like(&mut body, &child, size),
                _ => match cluster.frames.get(&child.at) {
                    Some(frame) => write_block(&mut body, &child, frame)?,
                    None => body.extend_from_slice(child.bytes),
                },
            }
        }

        let mut out = Vec::with_capacity(body.len() + 16);
        write_master(&mut out, cluster.header, crc, &body);
        self.prev_size = Some(out.len() as u64);
        self.write(&out)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.output.write_all(bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }
}

/// The EBML header, with DocTypeVersion at least 4 and EBMLMaxSizeLength
/// at least 8: BlockAdditionMapping is a version 4 element, and the
/// Segment's size takes eight bytes
fn write_ebml_header(out: &mut Vec<u8>, header: Header, data: &[u8]) -> Result<(), Error> {
    let mut body = Vec::new();
    let mut crc = false;
    let mut versioned = false;
    for child in children(data)? {
        match child.header.id {
            id::CRC_32 => crc = true,
            id::DOC_TYPE => {
                let doc_type = String::from_utf8_lossy(child.data);
                let doc_type = doc_type.trim_end_matches('\0');
                if doc_type != "matroska" {
                    return Err(Error::Format(format!(
                        "the input is {doc_type:?}, not matroska"
                    )));
                }
                body.extend_from_slice(child.bytes);
            }
            id::DOC_TYPE_VERSION => {
                versioned = true;
                write_uint_like(&mut body, &child, read_uint(child.data)?.max(4));
            }
            id::EBML_MAX_SIZE_LENGTH => {
                write_uint_like(&mut body, &child, read_uint(child.data)?.max(8));
            }
            _ => body.extend_from_slice(child.bytes),
        }
    }
    if !versioned {
        write_uint(&mut body, id::DOC_TYPE_VERSION, 4);
    }

    write_master(out, header, crc, &body);
    Ok(())
}

/// `element`, a SimpleBlock or a BlockGroup, with `frame` in its block
fn write_block(out: &mut Vec<u8>, element: &Child, frame: Frame) -> Result<(), Error> {
    if element.header.id == id::SIMPLE_BLOCK {
        return write_frame(out, element, frame);
    }

    let mut body = Vec::new();
    let mut crc = false;
    for child in children(element.data)? {
        match child.header.id {
            id::CRC_32 => crc = true,
            id::BLOCK => write_frame(&mut body, &child, frame)?,
            _ => body.extend_from_slice(child.bytes),
        }
    }
    write_master(out, element.header, crc, &body);
    Ok(())
}

/// `block`, a Block or a SimpleBlock, with `frame` behind its own head
fn write_frame(out: &mut Vec<u8>, block: &Child, frame: Frame) -> Result<(), Error> {
    let head = block_head(block.data)?.length;
    block.header.resized((head + frame.len()) as u64).write(out);
    out.extend_from_slice(&block.data[..head]);
    out.extend_from_slice(frame);
    Ok(())
}

/// `child` with `value`, in as many bytes as its old value took where it
/// fits, so an unchanged value is the same bytes
fn write_uint_like(out: &mut Vec<u8>, child: &Child, value: u64) {
    let length = child.data.len();
    if length > 8 || (length < 8 && value >> (8 * length) != 0) {
        return write_uint(out, child.header.id, value);
    }

    child.header.resized(length as u64).write(out);
    out.extend_from_slice(&value.to_be_bytes()[8 - length..]);
}

/// What the copy reads of a Block or SimpleBlock ahead of its frame
struct BlockHead {
    track: u64,
    timecode: i16,
    flags: u8,
    /// The bytes the head takes
    length: usize,
}

fn block_head(data: &[u8]) -> Result<BlockHead, Error> {
    let cut = || Error::Format("a block is cut short".to_owned());
    let (track, n) = read_vint(data).ok_or_else(cut)?;
    let n = usize::from(n);
    let rest = data.get(n..n + 3).ok_or_else(cut)?;

    Ok(BlockHead {
        track,
        timecode: i16::from_be_bytes([rest[0], rest[1]]),
        flags: rest[2],
        length: n + 3,
    })
}

/// The block of `element`, a SimpleBlock or a BlockGroup
fn block_data<'a>(element: &Child<'a>) -> Result<&'a [u8], Error> {
    if element.header.id == id::SIMPLE_BLOCK {
        return Ok(element.data);
    }

    children(element.data)?
        .into_iter()
        .find(|c| c.header.id == id::BLOCK)
        .map(|c| c.data)
        .ok_or_else(|| Error::Format("a BlockGroup has no Block".to_owned()))
}

/// The data of `header`'s element, read whole
fn read_data(input: &mut impl Read, header: Header) -> Result<Vec<u8>, Error> {
    let size = header.size.ok_or_else(|| unknown_size(header.id))?;
    if size > MAX_READ {
        return Err(too_large(header.id));
    }

    let mut data = Vec::with_capacity(size as usize);
    input.take(size).read_to_end(&mut data)?;
    if (data.len() as u64) < size {
        return Err(cut_short(header.id));
    }
    Ok(data)
}

/// A Segment's children, and what starts a file or a Segment. Any of them
/// ends a cluster of unknown size
fn ends_cluster(id: Id) -> bool {
    matches!(
        id,
        id::SEEK_HEAD
            | id::INFO
            | id::TRACKS
            | id::CHAPTERS
            | id::CLUSTER
            | id::CUES
            | id::ATTACHMENTS
            | id::TAGS
            | id::EBML
            | id::SEGMENT
    )
}

fn unknown_size(id: Id) -> Error {
    Error::Format(format!("element {id:#x} has an unknown size"))
}

fn cut_short(id: Id) -> Error {
    Error::Format(format!("the file ends inside element {id:#x}"))
}

fn too_large(id: Id) -> Error {
    Error::Format(format!(
        "element {id:#x} is larger than {MAX_READ} bytes, likely a damaged size"
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::testing::{
        Element, block, block_group, cluster, ebml_header, matroska, simple_block,
    };

    /// `input` copied, each block of `rewritten` replaced by what `rewrite`
    /// makes of it
    fn copy(
        input: &[u8],
        rewritten: &[u64],
        mut rewrite: impl FnMut(Block) -> FrameBuf,
    ) -> Result<Vec<u8>, Error> {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
        fs::write(&from, input).unwrap();

        let edits = CopyEdits {
            rewritten: rewritten.to_vec(),
        };
        let mut copier = Copier::open(&from, &to, edits)?;
        while let Some(block) = copier.next()? {
            let (track, decoded) = (block.track, block.decoded);
            let frame = rewrite(block);
            copier.replace(track, decoded, frame)?;
        }
        copier.finish()?;

        Ok(fs::read(&to).unwrap())
    }

    fn refused(result: Result<(), Error>, reason: &str) -> bool {
        matches!(result, Err(Error::Format(r)) if r.contains(reason))
    }

    fn file(elements: &[Element]) -> Vec<u8> {
        elements.iter().flat_map(Element::bytes).collect()
    }

    /// Track 1 in SimpleBlocks and a BlockGroup, track 2 between them, over
    /// two clusters, with elements the copy passes through
    fn film(one: &[u8], two: &[u8]) -> Vec<u8> {
        matroska(vec![
            Element::Master(
                id::INFO,
                vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
            ),
            Element::Data(id::VOID, vec![0; 8]),
            cluster(
                0,
                vec![
                    simple_block(1, 0, one),
                    simple_block(2, 0, b"audio"),
                    block_group(1, 40, two, vec![Element::uint(id::BLOCK_DURATION, 40)]),
                    Element::Data(id::VOID, vec![0; 2]),
                    Element::Data(0x6666, b"unknown".to_vec()),
                ],
            ),
            cluster(
                80,
                vec![simple_block(2, -5, b"audio"), simple_block(1, 0, b"three")],
            ),
        ])
    }

    #[test]
    fn a_copy_that_rewrites_nothing_is_the_input() {
        let input = film(b"one", b"two");
        let output = copy(&input, &[], |_| unreachable!("nothing is rewritten"));
        assert_eq!(output.unwrap(), input);

        // every frame handed out and given back as it was
        let mut blocks = Vec::new();
        let output = copy(&input, &[1, 2], |block| {
            blocks.push((block.track, block.decoded, block.timestamp));
            block.frame.to_vec()
        });
        assert_eq!(output.unwrap(), input);
        assert_eq!(
            blocks,
            [(1, 0, 0), (2, 0, 0), (1, 1, 40), (2, 1, 75), (1, 2, 80)]
        );
    }

    #[test]
    fn a_frame_that_grows_and_one_that_shrinks_resize_their_elements() {
        // 300 bytes take a longer size for the block and its cluster
        let grown = vec![7; 300];
        let output = copy(&film(b"one", b"two"), &[1], |block| match block.decoded {
            0 => grown.clone(),
            1 => b"2".to_vec(),
            _ => block.frame.to_vec(),
        });

        assert_eq!(output.unwrap(), film(&grown, b"2"));
    }

    #[test]
    fn a_cluster_keeps_its_crc_32_position_and_prev_size_true() {
        let first = |frame: &[u8], position| {
            Element::Checked(
                id::CLUSTER,
                vec![
                    Element::uint(id::TIMESTAMP, 0),
                    Element::uint(id::POSITION, position),
                    simple_block(1, 0, frame),
                ],
            )
        };
        let second = |frame: &[u8], position, prev_size| {
            let group = Element::Data(id::BLOCK, block(1, 0, 0, frame));
            Element::Checked(
                id::CLUSTER,
                vec![
                    Element::uint(id::TIMESTAMP, 40),
                    Element::uint(id::POSITION, position),
                    Element::uint(id::PREV_SIZE, prev_size),
                    Element::Checked(id::BLOCK_GROUP, vec![group]),
                ],
            )
        };
        let input = matroska(vec![first(b"one", 0), second(b"two", 1, 1)]);

        let output = copy(&input, &[1], |block| vec![block.decoded as u8; 100]);
        let size = first(&[0; 100], 0).bytes().len() as u64;
        let expected = matroska(vec![first(&[0; 100], 0), second(&[1; 100], size, size)]);
        assert_eq!(output.unwrap(), expected);
    }

    #[test]
    fn a_segment_or_cluster_of_unknown_size_gets_its_size() {
        let blocks =
            |frame: &[u8]| vec![Element::uint(id::TIMESTAMP, 0), simple_block(1, 0, frame)];
        // one cluster ends at the Tags, the other at the end of the file
        let input = file(&[
            ebml_header("matroska", 4, 8),
            Element::Unsized(
                id::SEGMENT,
                vec![
                    Element::Unsized(id::CLUSTER, blocks(b"one")),
                    Element::Master(id::TAGS, Vec::new()),
                    Element::Unsized(id::CLUSTER, blocks(b"two")),
                ],
            ),
        ]);

        let output = copy(&input, &[1], |block| block.frame.repeat(2));
        let expected = matroska(vec![
            Element::Master(id::CLUSTER, blocks(b"oneone")),
            Element::Master(id::TAGS, Vec::new()),
            Element::Master(id::CLUSTER, blocks(b"twotwo")),
        ]);
        assert_eq!(output.unwrap(), expected);
    }

    #[test]
    fn every_block_handed_out_is_replaced_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
        fs::write(&from, film(b"one", b"two")).unwrap();
        let open = || {
            let edits = CopyEdits { rewritten: vec![1] };
            Copier::open(&from, &to, edits).unwrap()
        };

        let mut copier = open();
        copier.next().unwrap();
        let next = copier.next().map(|_| ());
        assert!(refused(next, "not replaced before the next"));

        let mut copier = open();
        copier.next().unwrap();
        assert!(refused(copier.replace(1, 1, Vec::new()), "not handed out"));
        copier.replace(1, 0, Vec::new()).unwrap();
        assert!(refused(
            copier.replace(1, 0, Vec::new()),
            "replaced already"
        ));

        let mut copier = open();
        copier.next().unwrap();
        assert!(refused(copier.finish(), "never replaced"));

        assert!(refused(open().finish(), "never handed out"));
    }

    #[test]
    fn a_laced_frame_a_second_segment_and_webm_fail_the_copy() {
        let laced = Element::Data(id::SIMPLE_BLOCK, block(1, 0, 0x82, b"frames"));
        let input = matroska(vec![cluster(0, vec![laced])]);
        let rewritten = copy(&input, &[1], |block| block.frame.to_vec());
        assert!(refused(rewritten.map(|_| ()), "laced"));
        // another track's laced blocks are copied as they are
        let copied = copy(&input, &[2], |_| unreachable!("track 2 has no blocks"));
        assert_eq!(copied.unwrap(), input);

        let segment = Element::Wide(id::SEGMENT, vec![cluster(0, Vec::new())]);
        let twice = file(&[ebml_header("matroska", 4, 8), segment.clone(), segment]);
        let copied = copy(&twice, &[], |_| unreachable!("nothing is rewritten"));
        assert!(refused(copied.map(|_| ()), "second Segment"));

        let webm = file(&[
            ebml_header("webm", 4, 8),
            Element::Wide(id::SEGMENT, Vec::new()),
        ]);
        let copied = copy(&webm, &[], |_| unreachable!("nothing is rewritten"));
        assert!(refused(copied.map(|_| ()), "not matroska"));
    }

    #[test]
    fn the_ebml_header_allows_what_the_copy_writes() {
        let segment = Element::Wide(
            id::SEGMENT,
            vec![cluster(0, vec![simple_block(1, 0, b"one")])],
        );
        let old = file(&[ebml_header("matroska", 2, 4), segment.clone()]);
        let copied = copy(&old, &[], |_| unreachable!("nothing is rewritten"));

        assert_eq!(
            copied.unwrap(),
            file(&[ebml_header("matroska", 4, 8), segment])
        );
    }

    /// Set `REMUXKIT_DV_CLIP` to a Matroska file that allows eight-byte sizes
    /// to copy it with its track 1 handed out and given back as it was
    #[test]
    fn a_file_given_its_own_frames_back_is_the_same_file() {
        let Ok(clip) = std::env::var("REMUXKIT_DV_CLIP") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let copied = dir.path().join("copy.mkv");
        let edits = CopyEdits { rewritten: vec![1] };
        let mut copier = Copier::open(clip.as_ref(), &copied, edits).unwrap();
        let mut blocks = 0;
        while let Some(block) = copier.next().unwrap() {
            let (track, decoded, frame) = (block.track, block.decoded, block.frame.to_vec());
            copier.replace(track, decoded, frame).unwrap();
            blocks += 1;
        }
        copier.finish().unwrap();
        assert!(blocks > 0);

        let mut a = io::BufReader::new(File::open(&clip).unwrap());
        let mut b = io::BufReader::new(File::open(&copied).unwrap());
        let (mut left, mut right) = (vec![0; BUFFER], vec![0; BUFFER]);
        let mut at = 0;
        loop {
            let n = a.read(&mut left).unwrap();
            b.read_exact(&mut right[..n]).unwrap();
            if let Some(i) = (0..n).find(|&i| left[i] != right[i]) {
                panic!("the copy differs at byte {}", at + i);
            }
            if n == 0 {
                break;
            }
            at += n;
        }
        assert_eq!(b.read(&mut right).unwrap(), 0, "the copy is longer");
    }
}
