use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::time::Duration;

use super::clusters::{Clusters, Found, Input, MOST_HEADER_BYTES, Stop, Take};
use super::head::{AttachedFile, Chapters, DocType, SegmentInfo, Tags, readable};
use super::{Reading, Warning, block_tick};
use crate::ebml::{Header, readable_children};
use crate::id::{self, Id};
use crate::identify::{read_fields_of_each, tracks_elements};
use crate::layout::{Layout, Placed, read_placed};
use crate::track_start::{MOST_INFO_BYTES, MOST_TRACKS_BYTES};
use crate::{Error, Packet, TrackEntry};

/// The read buffer under the file. It holds the headers and the small
/// blocks. A seek over a larger block of a track nobody reads leaves the
/// buffer, so that block's bytes are never read
const READ_BUFFER: usize = 64 << 10;

/// The largest EBML header, Chapters or Tags a read holds
const MOST_HEAD_BYTES: u64 = 64 << 20;

/// The bytes read at a time while looking for a cluster past damage
const RESYNC_CHUNK: usize = 1 << 16;

/// The bytes a Cluster's element starts with
const CLUSTER_ID: [u8; 4] = [0x1F, 0x43, 0xB6, 0x75];

/// A file's input, which passes over bytes by a seek
struct Seeking<R>(BufReader<R>);

impl<R: Read> Read for Seeking<R> {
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

impl<R: Read + Seek> Input for Seeking<R> {
    fn pass_over(&mut self, count: u64) -> io::Result<()> {
        let count = i64::try_from(count).map_err(|_| io::ErrorKind::InvalidInput)?;

        self.0.seek_relative(count)
    }

    fn mark(&mut self) -> io::Result<Option<u64>> {
        self.0.stream_position().map(Some)
    }

    fn back_to(&mut self, mark: u64) -> io::Result<()> {
        self.0.seek(SeekFrom::Start(mark)).map(drop)
    }
}

/// A Matroska or WebM file read with seeks.
///
/// `open` reads what the file holds ahead of its clusters and what its
/// SeekHeads list behind them. `next_packet` then reads the clusters once,
/// in file order. A file that ends inside an element ends there, and a
/// damaged stretch is passed over to the next cluster. Both leave a
/// warning
pub struct MatroskaFile<R: Read + Seek> {
    clusters: Clusters<Seeking<R>>,
    len: u64,
    first_cluster: Option<u64>,
    doc_type: DocType,
    info: SegmentInfo,
    chapters: Option<Chapters>,
    tags: Option<Tags>,
    attachments: Vec<AttachedFile>,
    reading: Reading,
    /// How far every time is moved. `None` until the clusters are looked
    /// at for a block before 0
    moved_by: Option<Duration>,
    /// The furthest byte the packets given so far reach
    reached: u64,
    /// While the read of the packets looks for a block before 0 itself:
    /// the ticks from which a cluster's Timestamp rules such a block out.
    /// `None` without that look, and once it has ended
    looks_below: Option<u64>,
    /// Whether that look met a block before 0
    met_before_0: bool,
    warnings: Vec<Warning>,
}

impl<R: Read + Seek> MatroskaFile<R> {
    /// Reads the elements ahead of the clusters, and those the SeekHeads
    /// list behind them. No cluster is read. Where Info, Tracks, an entry,
    /// Chapters or Tags do not read whole, what reads of them is given,
    /// with a warning.
    ///
    /// Fails for a file whose TimestampScale is 0 (RFC 9559, 5.1.2.9, rules
    /// it out) or does not read. Such a file is broken: every time counts
    /// by the scale
    pub fn open(input: R) -> Result<MatroskaFile<R>, Error> {
        let mut input = BufReader::with_capacity(READ_BUFFER, input);
        let layout = Layout::read(&mut input)?;
        let len = input.seek(SeekFrom::End(0))?;
        let whole = |input: &mut BufReader<R>, element: Placed, most: u64| {
            let too_large = || {
                let id = element.header.id;
                Error::Format(format!("element {id:#x} is larger than {most} bytes"))
            };
            read_placed(input, element, most)?.ok_or_else(too_large)
        };

        // an element that does not read whole gives what reads of it, with
        // a warning. The file's blocks do not hang on it
        let mut warnings = Vec::new();
        let mut left_out = |id: Id, at: u64, reason: String| {
            warnings.push(Warning::LeftOut { id, at, reason });
        };
        // the data of `element`, and the children of it that read
        let mut held = |input: &mut BufReader<R>, element: Placed, most: u64| {
            let data = match whole(input, element, most) {
                Ok(data) => data,
                Err(Error::Io(error)) => return Err(Error::Io(error)),
                Err(error) => {
                    left_out(element.header.id, element.at, error.to_string());
                    return Ok(Vec::new());
                }
            };
            let (read, reason) = readable(&data);
            if let Some(reason) = reason {
                left_out(element.header.id, element.at, reason);
            }

            Ok(read.to_vec())
        };

        let ebml = whole(&mut input, layout.ebml, MOST_HEAD_BYTES)?;
        let info = match layout.first(id::INFO) {
            Some(info) => SegmentInfo::from_data(&held(&mut input, info, MOST_INFO_BYTES)?)?,
            None => SegmentInfo::default(),
        };

        // each entry that reads, with where it starts in the file
        let mut entries = Vec::new();
        for tracks in tracks_elements(&layout) {
            let data = held(&mut input, tracks, MOST_TRACKS_BYTES)?;
            let children = readable_children(&data).into_iter();
            for child in children.filter(|child| child.header.id == id::TRACK_ENTRY) {
                let at = tracks.data_at() + child.at as u64;
                entries.push((TrackEntry::from_source(child.data), at));
            }
        }
        let chapters = match layout.first(id::CHAPTERS) {
            Some(element) => {
                let data = held(&mut input, element, MOST_HEAD_BYTES)?;
                Chapters::from_source(&data)
                    .ok()
                    .filter(|_| !data.is_empty())
            }
            None => None,
        };
        let mut tags = Tags::default();
        for element in layout.all(id::TAGS) {
            // what `held` gives reads as children
            let _ = tags.add(&held(&mut input, element, MOST_HEAD_BYTES)?);
        }

        // an entry that does not read, or has no TrackNumber for a block to
        // name, is left out on its own. So is one whose TrackNumber an
        // entry ahead of it has: Tracks may be written again as it is (RFC
        // 9559, 5.1.4), which says nothing new, and an entry that says
        // something else of the same track is not told from damage
        let mut read_entries: Vec<TrackEntry> = Vec::new();
        for (entry, at) in entries {
            let entry = entry.and_then(|entry| match entry.number() {
                Some(_) => Ok(entry),
                None => Err(Error::Format("the entry has no TrackNumber".to_owned())),
            });
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    left_out(id::TRACK_ENTRY, at, error.to_string());
                    continue;
                }
            };
            let first = (read_entries.iter()).find(|first| first.number() == entry.number());
            match first {
                None => read_entries.push(entry),
                Some(first) if first.data() == entry.data() => {}
                Some(_) => {
                    let reason = "an entry ahead of it has its TrackNumber";
                    left_out(id::TRACK_ENTRY, at, reason.to_owned());
                }
            }
        }
        let entries = read_entries;

        let mut attachments = Vec::new();
        for element in layout.all_as_found(id::ATTACHMENTS) {
            let files =
                read_fields_of_each(&mut input, element, id::ATTACHED_FILE, &[id::FILE_DATA])?;
            for (_, fields) in files {
                let mut stepped_over = fields.stepped_over.iter();
                let data = stepped_over.find(|field| field.header.id == id::FILE_DATA);
                let data = data.map(|data| data.data_at()..data.at + data.len());
                let place = attachments.len() as u64 + 1;
                attachments.push(AttachedFile::from_fields(place, &fields.kept, data));
            }
        }

        let segment = layout.segment.data_at();
        let end = (layout.segment.header.size).map(|size| segment.saturating_add(size));
        let start = layout.first_cluster.unwrap_or(len);
        // the walk counts from where the input stands. Until now only the
        // look for a block before 0 put it there
        input.seek(SeekFrom::Start(start))?;

        Ok(MatroskaFile {
            clusters: Clusters::new(Seeking(input), start, len, end),
            len,
            first_cluster: layout.first_cluster,
            doc_type: DocType::of_header(&ebml),
            reading: Reading::new(info.timestamp_scale, entries),
            info,
            chapters,
            tags: Some(tags).filter(|tags| !tags.is_empty()),
            attachments,
            moved_by: None,
            reached: 0,
            looks_below: None,
            met_before_0: false,
            warnings,
        })
    }

    pub fn doc_type(&self) -> DocType {
        self.doc_type
    }

    pub fn info(&self) -> &SegmentInfo {
        &self.info
    }

    /// In file order. Each entry fits the packets the reader gives of its
    /// track: where the reader undoes the encodings, the entry has no
    /// ContentEncodings and its CodecPrivate is decoded
    pub fn tracks(&self) -> &[TrackEntry] {
        &self.reading.entries
    }

    pub fn chapters(&self) -> Option<&Chapters> {
        self.chapters.as_ref()
    }

    pub fn tags(&self) -> Option<&Tags> {
        self.tags.as_ref()
    }

    /// In the order of their places
    pub fn attachments(&self) -> &[AttachedFile] {
        &self.attachments
    }

    /// Writes the data of `file`, one of `attachments`, to `out`: nothing
    /// for one without data. The reader goes on with its packets where it
    /// stood
    pub fn copy_attachment(
        &mut self,
        file: &AttachedFile,
        out: &mut impl Write,
    ) -> Result<(), Error> {
        let Some(data) = file.data.clone() else {
            return Ok(());
        };

        let place = file.place;
        let length = data.end.checked_sub(data.start).ok_or_else(|| {
            Error::Format(format!(
                "attachment {place} has data that ends before it starts"
            ))
        })?;
        let back = self.clusters.position();
        let input = &mut self.clusters.input.0;
        input.seek(SeekFrom::Start(data.start))?;
        let copied = io::copy(&mut input.by_ref().take(length), out)?;
        input.seek(SeekFrom::Start(back))?;
        if copied < length {
            return Err(Error::Format(format!(
                "the file ends inside attachment {place}"
            )));
        }

        Ok(())
    }

    /// The tracks whose packets the reader gives, by TrackNumber. It gives
    /// every track's until this is called. It holds for the blocks read
    /// from then on. The packet `next_time` has told the time of is read
    pub fn read_tracks(&mut self, numbers: &[u64]) {
        self.reading.read_tracks(numbers);
    }

    /// The tracks whose frames, BlockAdditionals and CodecPrivate stay as
    /// the file stores them, with their entries' ContentEncodings. The
    /// reader undoes zlib and header stripping for every other track. It
    /// holds for the blocks read from then on. The packet `next_time` has
    /// told the time of is read
    pub fn keep_encodings(&mut self, numbers: &[u64]) {
        self.reading.keep_encodings(numbers);
    }

    /// Each track whose encodings the reader cannot undo, by TrackNumber,
    /// with why: `is compressed with bzlib`. A packet of such a track
    /// fails unless `keep_encodings` names the track
    pub fn refused_encodings(&self) -> Vec<(u64, &str)> {
        self.reading.refused()
    }

    /// How far the reader moves every time later. It is more than zero for
    /// a file whose earliest block lies before 0. The first call looks for
    /// such a block: it reads the head of each block of the clusters that
    /// can hold one
    pub fn moved_by(&mut self) -> Result<Duration, Error> {
        if let Some(moved_by) = self.moved_by {
            return Ok(moved_by);
        }

        let earliest = self.earliest_ticks()?;
        let moved = earliest.min(0).unsigned_abs();
        let moved_by = Duration::from_nanos(moved.saturating_mul(self.info.timestamp_scale));
        self.reading.moved = moved;
        self.moved_by = Some(moved_by);

        Ok(moved_by)
    }

    /// Moves every time later by the furthest a block can lie before 0,
    /// and looks at no cluster for it: 32,768 ticks, times the largest
    /// TrackTimestampScale where a track has one. `moved_by` then gives
    /// that move. For a caller that takes the move off again, as
    /// extraction does. It holds for the blocks read from then on
    pub fn move_by_the_most(&mut self) -> Duration {
        let moved = self.reading.most_before_its_cluster();
        let moved_by = Duration::from_nanos(moved.saturating_mul(self.info.timestamp_scale));
        self.reading.moved = moved;
        self.moved_by = Some(moved_by);

        moved_by
    }

    /// Moves no time, and leaves the look for a block before 0 to the read
    /// of the packets: `met_a_block_before_0` tells once a block shows
    /// that `moved_by` would have moved the file for. Few files hold one,
    /// and the look ahead reads the head of each block of a film's first
    /// half minute. A caller that has to move such a file reads it again
    /// from its start, with `moved_by`. `moved_by` gives no move after
    /// this. For a reader that has given no packet yet
    pub fn look_as_blocks_are_read(&mut self) {
        self.reading.moved = 0;
        self.moved_by = Some(Duration::ZERO);
        self.looks_below = Some(self.reading.most_before_its_cluster());
    }

    /// Whether a block the read has come past lies before 0, among the
    /// clusters `moved_by` looks at: those ahead of the first one whose
    /// Timestamp rules such a block out. A block of a track that is not
    /// read counts, as it does for `moved_by`. Only after
    /// `look_as_blocks_are_read`
    pub fn met_a_block_before_0(&self) -> bool {
        self.met_before_0
    }

    /// The time of the packet `next_packet` gives next. `None` at the end
    pub fn next_time(&mut self) -> Result<Option<Duration>, Error> {
        self.fill()?;

        Ok(self.reading.time())
    }

    /// The next packet in file order, with its TrackNumber. `None` at the
    /// end
    pub fn next_packet(&mut self) -> Result<Option<(u64, Packet<'_>)>, Error> {
        self.fill()?;

        Ok(self.reading.give(&self.clusters.held))
    }

    /// How many bytes of the file the packets given so far reach. It
    /// never goes back, though a read that goes on past damage may
    pub fn position(&self) -> u64 {
        self.reached
    }

    /// The file's length in bytes
    #[expect(
        clippy::len_without_is_empty,
        reason = "a file that opened holds an EBML header and a Segment"
    )]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// The warnings of what `open` left out, and of the damage and the
    /// cut-off end met so far
    pub fn take_warnings(&mut self) -> Vec<Warning> {
        self.warnings.append(&mut self.reading.warnings);

        std::mem::take(&mut self.warnings)
    }

    /// Reads on until a packet is held to give. Nothing is held at the end
    fn fill(&mut self) -> Result<(), Error> {
        if self.reading.current.is_some() || self.clusters.ended() {
            return Ok(());
        }

        self.moved_by()?;
        loop {
            let reading = &self.reading;
            let (looks_below, met_before_0) = (&mut self.looks_below, &mut self.met_before_0);
            let read = self.clusters.next(&mut |found| {
                // the look ends at the first cluster that can hold no
                // block before 0, as the look ahead does
                match *looks_below {
                    Some(below) if found.cluster < below => {
                        *met_before_0 |= reading.lies_before_0(found);
                    }
                    Some(_) => *looks_below = None,
                    None => {}
                }

                reading.take(found)
            });
            self.reached = self.reached.max(self.clusters.position());
            match read {
                Ok(Some(block)) => return self.reading.hold(block, &self.clusters.held),
                Ok(None) => return Ok(()),
                Err(stop) => self.stopped(stop)?,
            }
        }
    }

    /// The earliest time of a block, in ticks, among the clusters that can
    /// hold one before 0. 0 when none does. The walk then stands at the
    /// first cluster again
    fn earliest_ticks(&mut self) -> Result<i64, Error> {
        let Some(first) = self.first_cluster else {
            return Ok(0);
        };

        self.restart_at(first)?;
        let mut earliest = 0;
        // a block that names no entry is no block of a track, and moves
        // nothing
        let known = self.reading.own_scales();
        // a cluster whose Timestamp is this many ticks or more holds no
        // block before 0
        let none_from = self.reading.most_before_its_cluster();
        let mut look = |found: Found| match found.cluster < none_from {
            true => {
                let track = known.iter().find(|(number, _)| *number == found.track);
                if let Some((_, own_scale)) = track {
                    let time = block_tick(found.cluster, found.ticks, *own_scale);
                    earliest = earliest.min(time);
                }
                Take::PassOver
            }
            false => Take::Stop,
        };
        // the read of the packets warns of what this look meets
        let warned = self.warnings.len();
        loop {
            match self.clusters.next(&mut look) {
                Ok(_) => break,
                Err(stop) => self.stopped(stop)?,
            }
        }

        self.warnings.truncate(warned);
        self.restart_at(first)?;

        Ok(earliest)
    }

    /// Puts the input and the walk at byte `at`
    fn restart_at(&mut self, at: u64) -> Result<(), Error> {
        self.clusters.input.0.seek(SeekFrom::Start(at))?;
        self.clusters.restart_at(at);

        Ok(())
    }

    /// Ends the read at the element that `stop` stopped, with a warning.
    /// Damage goes on at the next cluster after it
    fn stopped(&mut self, stop: Stop) -> Result<(), Error> {
        let at = self.clusters.element_at();
        let reason = match stop {
            Stop::Io(error) => return Err(Error::Io(error)),
            Stop::CutShort => None,
            Stop::Damaged(reason) => Some(reason),
        };

        // an element that says it runs past the file's end is the cut-off
        // end of the file only when no cluster follows it. Where one does,
        // a damaged size said so
        let resumed_at = self.next_cluster_start(at + 1)?;
        let reason = match (reason, resumed_at) {
            (Some(reason), _) => reason,
            (None, Some(_)) => "an element runs past the end of the file".to_owned(),
            (None, None) => {
                self.clusters.end();
                self.warnings.push(Warning::CutShort { at });
                return Ok(());
            }
        };
        match resumed_at {
            Some(next) => self.restart_at(next)?,
            None => self.clusters.end(),
        }
        self.warnings.push(Warning::Damaged {
            at,
            reason,
            resumed_at,
        });

        Ok(())
    }

    /// Looks for the first cluster that starts at `from` or after. A
    /// cluster starts with its ID, a size that reads, and a Timestamp or
    /// CRC-32 as its first child
    fn next_cluster_start(&mut self, from: u64) -> Result<Option<u64>, Error> {
        let input = &mut self.clusters.input.0;
        input.seek(SeekFrom::Start(from))?;
        let mut window = Vec::with_capacity(2 * RESYNC_CHUNK);
        let mut window_at = from;
        loop {
            let read = (input.by_ref())
                .take(RESYNC_CHUNK as u64)
                .read_to_end(&mut window)?;
            let at_end = read == 0;

            let mut search = 0;
            while let Some(found) =
                (window[search..].windows(CLUSTER_ID.len())).position(|bytes| bytes == CLUSTER_ID)
            {
                let candidate = search + found;
                // a cluster's header and its first child's need 2 * 12 bytes
                if window.len() - candidate < 2 * MOST_HEADER_BYTES as usize && !at_end {
                    break;
                }

                if starts_cluster(&window[candidate..]) {
                    return Ok(Some(window_at + candidate as u64));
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
