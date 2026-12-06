use std::io::{self, BufRead, BufReader, Read};
use std::time::Duration;

use super::clusters::{Clusters, Input, Stop};
use super::head::{Chapters, SegmentInfo, Tags};
use super::{Reading, Warning};
use crate::ebml::{Header, children};
use crate::read::{read_data, too_large, unknown_size};
use crate::track_start::{MOST_INFO_BYTES, MOST_TRACKS_BYTES};
use crate::{Error, Frames, Packet, TrackEntry, id};

/// The read buffer under the stream
const READ_BUFFER: usize = 64 << 10;

/// The largest Chapters or Tags a read holds
const MOST_HEAD_BYTES: u64 = 64 << 20;

/// The data of the element of `header`, which the input reads next. Fails
/// for one of more than `most` bytes
fn held(input: &mut impl Read, header: Header, most: u64) -> Result<Vec<u8>, Error> {
    if header.size.is_some_and(|size| size > most) {
        return Err(too_large(header.id, most));
    }

    read_data(input, header)
}

/// A stream's input, which passes over bytes by reading them
struct Forward<R>(BufReader<R>);

impl<R: Read> Read for Forward<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.read(bytes)
    }

    // what the buffer holds is copied out of it here. A walk reads a few
    // bytes at a time, several times a block, and this keeps such a read
    // from being a call, whatever the input under the buffer is
    #[inline]
    fn read_exact(&mut self, bytes: &mut [u8]) -> io::Result<()> {
        if let Some(held) = self.0.buffer().get(..bytes.len()) {
            bytes.copy_from_slice(held);
            self.0.consume(bytes.len());
            return Ok(());
        }

        self.0.read_exact(bytes)
    }
}

impl<R: Read> Input for Forward<R> {
    fn pass_over(&mut self, count: u64) -> io::Result<()> {
        let passed = io::copy(&mut self.0.by_ref().take(count), &mut io::sink())?;
        match passed == count {
            true => Ok(()),
            false => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }

    fn mark(&mut self) -> io::Result<Option<u64>> {
        Ok(None)
    }

    fn back_to(&mut self, _: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// A Matroska stream read once from its start, as a pipe gives it.
///
/// Its Segment and its clusters may be of unknown size. A stream that is
/// damaged, or that ends inside an element, fails: nothing can be looked
/// for behind what a pipe has given
pub struct MatroskaStream<R: Read> {
    clusters: Clusters<Forward<R>>,
    info: SegmentInfo,
    chapters: Option<Chapters>,
    tags: Option<Tags>,
    reading: Reading,
}

impl<R: Read> MatroskaStream<R> {
    /// Reads up to the first cluster
    pub fn open(input: R) -> Result<MatroskaStream<R>, Error> {
        let mut input = Forward(BufReader::with_capacity(READ_BUFFER, input));
        let ebml = Header::read(&mut input)?
            .filter(|header| header.id == id::EBML)
            .ok_or_else(|| Error::Format("the stream is not an EBML file".to_owned()))?;
        let mut at = ebml.len() as u64;
        at += held(&mut input, ebml, MOST_INFO_BYTES)?.len() as u64;

        // a Void or a CRC-32 may stand ahead of the Segment, as anywhere
        let no_segment = || Error::Format("no Segment follows the stream's EBML header".to_owned());
        let segment = loop {
            let header = Header::read(&mut input)?.ok_or_else(no_segment)?;
            at += header.len() as u64;
            match header.id {
                id::SEGMENT => break header,
                id::VOID | id::CRC_32 => {
                    let size = header.size.ok_or_else(|| unknown_size(header.id))?;
                    input.pass_over(size)?;
                    at += size;
                }
                _ => return Err(no_segment()),
            }
        };
        let end = segment.size.map(|size| at.saturating_add(size));

        let mut info = SegmentInfo::default();
        let mut entries: Vec<TrackEntry> = Vec::new();
        let (mut chapters, mut tags) = (None, Tags::default());
        let mut first_cluster = None;
        while end.is_none_or(|end| at < end) {
            let Some(header) = Header::read(&mut input)? else {
                break;
            };
            let header_at = at;
            at += header.len() as u64;
            if header.id == id::CLUSTER {
                first_cluster = Some((header, header_at));
                break;
            }

            let size = header.size.ok_or_else(|| unknown_size(header.id))?;
            let most = match header.id {
                id::INFO => MOST_INFO_BYTES,
                id::TRACKS => MOST_TRACKS_BYTES,
                id::CHAPTERS | id::TAGS => MOST_HEAD_BYTES,
                _ => {
                    input.pass_over(size)?;
                    at += size;
                    continue;
                }
            };

            let data = held(&mut input, header, most)?;
            at += size;
            match header.id {
                id::INFO => info = SegmentInfo::from_data(&data)?,
                id::TRACKS => {
                    for child in children(&data)? {
                        if child.header.id == id::TRACK_ENTRY {
                            let entry = TrackEntry::from_source(child.data)?;
                            let Some(number) = entry.number() else {
                                let reason = "an entry of the stream has no TrackNumber";
                                return Err(Error::Format(reason.to_owned()));
                            };
                            // Tracks may be written again as it is (RFC
                            // 9559, 5.1.4), which says nothing new
                            let mut ahead = entries.iter();
                            match ahead.find(|ahead| ahead.number() == Some(number)) {
                                None => entries.push(entry),
                                Some(first) if first.data() == entry.data() => {}
                                Some(_) => {
                                    return Err(Error::Format(format!(
                                        "two entries of the stream have TrackNumber {number}"
                                    )));
                                }
                            }
                        }
                    }
                }
                id::CHAPTERS => chapters = Some(Chapters::from_source(&data)?),
                _ => tags.add(&data)?,
            }
        }

        let mut clusters = Clusters::new(input, at, u64::MAX, end);
        match first_cluster {
            Some((header, at)) => clusters.start_in(header, at),
            None => clusters.end(),
        }

        Ok(MatroskaStream {
            clusters,
            reading: Reading::new(info.timestamp_scale, entries),
            info,
            chapters,
            tags: Some(tags).filter(|tags| !tags.is_empty()),
        })
    }

    pub fn info(&self) -> &SegmentInfo {
        &self.info
    }

    /// The entries the stream had ahead of its first cluster, in its
    /// order. Each fits the packets the reader gives of its track
    pub fn tracks(&self) -> &[TrackEntry] {
        &self.reading.entries
    }

    /// The Chapters the stream had ahead of its first cluster
    pub fn chapters(&self) -> Option<&Chapters> {
        self.chapters.as_ref()
    }

    /// The Tags the stream had ahead of its first cluster
    pub fn tags(&self) -> Option<&Tags> {
        self.tags.as_ref()
    }

    /// The time of the packet `next_packet` gives next. `None` at the end
    pub fn next_time(&mut self) -> Result<Option<Duration>, Error> {
        self.fill()?;

        Ok(self.reading.time())
    }

    /// The TrackNumber of the packet `next_packet` gives next. `None` at
    /// the end
    pub fn next_track(&mut self) -> Result<Option<u64>, Error> {
        self.fill()?;

        Ok(self.reading.track())
    }

    /// The frames of the packet `next_packet` gives next. The packet stays
    /// to be given. `None` at the end
    pub fn next_frames(&mut self) -> Result<Option<Frames<'_>>, Error> {
        self.fill()?;

        Ok(self.reading.frames(&self.clusters.held))
    }

    /// The next packet in the stream's order, with its TrackNumber. `None`
    /// at the end
    pub fn next_packet(&mut self) -> Result<Option<(u64, Packet<'_>)>, Error> {
        self.fill()?;

        Ok(self.reading.give(&self.clusters.held))
    }

    /// What the read met and went on from: a block before the stream's
    /// start, which is read at 0, and a size that is damaged, which leaves
    /// nothing out
    pub fn take_warnings(&mut self) -> Vec<Warning> {
        std::mem::take(&mut self.reading.warnings)
    }

    /// Reads on until a packet is held to give. Nothing is held at the
    /// end. A size that is damaged leaves nothing out: the walk holds the
    /// element it goes on with, and the read warns. Any other read that
    /// fails ends the stream: it has lost its place in the bytes
    fn fill(&mut self) -> Result<(), Error> {
        loop {
            if self.reading.current.is_some() || self.clusters.ended() {
                return Ok(());
            }

            let reading = &self.reading;
            let read = match self.clusters.next(&mut |found| reading.take(found)) {
                Ok(Some(block)) => self.reading.hold(block, &self.clusters.held),
                Ok(None) => Ok(()),
                Err(Stop::Io(error)) => Err(Error::Io(error)),
                Err(Stop::CutShort) => Err(Error::Format(format!(
                    "the stream ends inside an element at byte {}",
                    self.clusters.element_at()
                ))),
                Err(Stop::Damaged(reason)) => match self.clusters.held_at() {
                    Some(at) => {
                        let warning = Warning::DamagedSize { at, reason };
                        self.reading.warnings.push(warning);
                        continue;
                    }
                    None => Err(Error::Format(format!(
                        "the stream is damaged at byte {}: {reason}",
                        self.clusters.element_at()
                    ))),
                },
            };
            if read.is_err() {
                self.clusters.end();
            }

            return read;
        }
    }
}
