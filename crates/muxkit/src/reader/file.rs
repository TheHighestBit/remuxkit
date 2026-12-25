use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::time::Duration;

use super::clusters::{Block, Clusters, Found, Input, MOST_HEADER_BYTES, Stop, Take};
use super::head::{AttachedFile, Chapters, DocType, SegmentInfo, Tags, readable};
use super::resync::next_cluster_start;
use super::{Reading, Warning, block_tick};
use crate::ebml::readable_children;
use crate::id::{self, Id};
use crate::identify::{read_fields_of_each, tracks_elements};
use crate::index::cued_blocks_of;
use crate::layout::{Layout, Placed, read_placed};
use crate::track_start::{MOST_INFO_BYTES, MOST_TRACKS_BYTES};
use crate::{Error, Packet, TrackEntry};

/// The read buffer under the file. It holds the headers and the small
/// blocks. A seek over a larger block of a track nobody reads leaves the
/// buffer, so that block's bytes are never read
const READ_BUFFER: usize = 64 << 10;

/// The largest EBML header, Chapters or Tags a read holds
const MOST_HEAD_BYTES: u64 = 64 << 20;

/// The bytes the first read asks for where the reader lands by a jump and
/// may need little of what lies there. The buffer would ask for all it
/// holds, and a read costs by its bytes: 0.6 ms for 64 KiB against 0.2 ms
/// for 4 KiB, on a SATA SSD that is slow at random reads
const LANDING_READ: usize = 4 << 10;

/// The least that a jump over a large block passes over. A shorter pass
/// lies among small blocks, where a drive gives the bytes between them
/// about as fast as it jumps
const FAR_PASS: usize = 128 << 10;

/// How many full reads without a far pass come before the reads double. A
/// walk for one small track of a film with large video frames makes one or
/// two between its jumps, and larger ones there would be left half read
const FULL_READS_TO_GROW: u32 = 3;

/// The input under a file's buffer. The buffer asks it for as much as it
/// holds. A read gives as much of that as pays where the reader stands
struct Capped<R> {
    input: R,
    /// The most bytes the next read takes, where the reader knows that it
    /// needs little of what lies there. That read sets it back to no bound
    next_at_most: usize,
    /// The most bytes any read takes. It starts at `READ_BUFFER`, and
    /// doubles after each `FULL_READS_TO_GROW` reads that took as much, up
    /// to what the buffer holds. A pass of `FAR_PASS` or more sets it back
    at_most: usize,
    /// How many reads took `at_most` bytes since that last changed
    full_reads: u32,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let most = std::mem::replace(&mut self.next_at_most, usize::MAX);
        let most = most.min(self.at_most).min(bytes.len());
        let read = self.input.read(&mut bytes[..most])?;

        if most == self.at_most && most < bytes.len() {
            self.full_reads += 1;
            if self.full_reads == FULL_READS_TO_GROW {
                self.at_most *= 2;
                self.full_reads = 0;
            }
        }

        Ok(read)
    }
}

impl<R: Seek> Seek for Capped<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let is_near = match to {
            SeekFrom::Current(ahead) => (0..FAR_PASS as i64).contains(&ahead),
            SeekFrom::Start(_) | SeekFrom::End(_) => false,
        };
        if !is_near {
            self.at_most = READ_BUFFER;
            self.full_reads = 0;
        }

        self.input.seek(to)
    }
}

/// A file's input, which passes over bytes by a seek
struct Seeking<R>(BufReader<Capped<R>>);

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
        // a pass that lands far past what is held went over a large block,
        // a video frame of a track nobody reads. Often the next thing there
        // is the head of another one. So the first read is short, and
        // longer ones follow only where blocks to walk do. On a film read
        // for one audio track, 38 % of the reads of 64 KiB at such a place
        // were left after a block's head
        let held = self.0.buffer().len() as u64;
        if count.saturating_sub(held) >= FAR_PASS as u64 {
            self.0.get_mut().next_at_most = LANDING_READ;
        }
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

/// The read of some tracks by the file's cue points
struct ByCues {
    /// Where each block of the tracks lies: the byte of the file its
    /// cluster starts at, the block's place in that cluster's data, and
    /// its track. In the file's order
    places: Vec<(u64, u64, u64)>,
    /// How many of `places` are read
    read: usize,
    /// The cluster the read is in: the byte it starts at, and the byte its
    /// data starts at
    cluster: Option<(u64, u64)>,
    /// The bytes a read of a block asks for, for each track: enough for
    /// the largest block the track has had, from `LANDING_READ` to all the
    /// buffer holds
    block_reads: Vec<(u64, usize)>,
}

impl ByCues {
    /// The bytes the read of the block at place `at` asks for: what its
    /// track's blocks take, and as much more as reaches each block behind
    /// it in its cluster that one buffer holds with it. So blocks that lie
    /// close together still come by one read
    fn reach(&self, at: usize) -> usize {
        let asked = |track: u64| {
            let of_track = self.block_reads.iter().find(|(of, _)| *of == track);
            of_track.map_or(READ_BUFFER, |(_, asked)| *asked)
        };
        let Some(&(cluster_at, first, track)) = self.places.get(at) else {
            return READ_BUFFER;
        };

        let mut reach = asked(track);
        for &(of_cluster, relative, track) in &self.places[at + 1..] {
            let apart = usize::try_from(relative.saturating_sub(first)).unwrap_or(usize::MAX);
            let with_it = apart.saturating_add(asked(track));
            if of_cluster != cluster_at || with_it > READ_BUFFER {
                break;
            }

            reach = reach.max(with_it);
        }

        reach
    }

    /// Notes that a block of `track` took `bytes` bytes, so that the read
    /// of its next one asks for as much
    fn took(&mut self, track: u64, bytes: u64) {
        let asked = self.block_reads.iter_mut().find(|(of, _)| *of == track);
        if let Some((_, asked)) = asked
            && bytes > *asked as u64
        {
            let enough = usize::try_from(bytes).unwrap_or(READ_BUFFER);
            *asked = enough.next_power_of_two().min(READ_BUFFER);
        }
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
    /// Where the Segment's data starts, which a cue point counts from
    segment_data_at: u64,
    /// Where the file has its Cues
    cues: Option<Placed>,
    by_cues: Option<ByCues>,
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
    /// Whether a cue point the read went by led to no block of its track
    led_astray: bool,
    warnings: Vec<Warning>,
}

impl<R: Read + Seek> MatroskaFile<R> {
    /// Reads the elements ahead of the clusters, and those the SeekHeads
    /// list behind them. No cluster is read. Where Info, Tracks, an entry,
    /// Chapters or Tags do not read whole, what reads of them is given,
    /// with a warning. Bytes that are no element ahead of the first Cluster
    /// are passed over, and a Segment's size that ends ahead of its
    /// elements is taken as unknown, each with a warning
    /// (`Layout::read_mending`).
    ///
    /// Fails for a file whose TimestampScale is 0 (RFC 9559, 5.1.2.9, rules
    /// it out) or does not read. Such a file is broken: every time counts
    /// by the scale
    pub fn open(input: R) -> Result<MatroskaFile<R>, Error> {
        MatroskaFile::open_with_read_buffer(input, READ_BUFFER)
    }

    /// `open`, with a read buffer of `bytes`, and of 64 KiB at the least.
    ///
    /// The first reads take 64 KiB. They grow to the whole buffer while the
    /// reader goes on without a jump over a large block, and start from
    /// 64 KiB again behind such a jump. So a reader that keeps most of a
    /// file gets it in large reads, and a reader of a small track still
    /// leaves out the large blocks around it. A SATA SSD gives 242 MB/s in
    /// reads of 64 KiB and 419 MB/s in reads of 4 MiB [measured]
    pub fn open_with_read_buffer(input: R, bytes: usize) -> Result<MatroskaFile<R>, Error> {
        let input = Capped {
            input,
            next_at_most: usize::MAX,
            at_most: READ_BUFFER,
            full_reads: 0,
        };
        let mut input = BufReader::with_capacity(bytes.max(READ_BUFFER), input);
        let (layout, mut warnings) = Layout::read_mending(&mut input)?;
        let len = input.seek(SeekFrom::End(0))?;
        let whole = |input: &mut BufReader<Capped<R>>, element: Placed, most: u64| {
            let too_large = || {
                let id = element.header.id;
                Error::Format(format!("element {id:#x} is larger than {most} bytes"))
            };
            read_placed(input, element, most)?.ok_or_else(too_large)
        };

        // an element that does not read whole gives what reads of it, with
        // a warning. The file's blocks do not hang on it
        let mut left_out = |id: Id, at: u64, reason: String| {
            warnings.push(Warning::LeftOut { id, at, reason });
        };
        // the data of `element`, and the children of it that read
        let mut held = |input: &mut BufReader<Capped<R>>, element: Placed, most: u64| {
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
        let chapters = match layout.listed_or_first(id::CHAPTERS) {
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
                    let reason = "an earlier entry has the same TrackNumber";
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
            segment_data_at: segment,
            cues: layout.first(id::CUES),
            by_cues: None,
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
            led_astray: false,
            warnings,
        })
    }

    /// The input the reader reads. Its place is the reader's to keep
    pub fn get_ref(&self) -> &R {
        &self.clusters.input.0.get_ref().input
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

    /// Reads the blocks of `tracks` alone, each a TrackNumber with how
    /// many blocks the track has, and goes by the file's cue points to
    /// find them, where those list that many blocks of each. The reader
    /// then goes straight to each block, and reads nothing of what lies
    /// between them. Returns whether it does.
    ///
    /// Nothing makes a file's Cues list every block of a track. So the
    /// caller says how many blocks each track has, by a count it trusts,
    /// such as the track's own statistics. `false` leaves the reader as it
    /// was: the file has no Cues that read, they list another number of
    /// blocks of one of the tracks, or a cue point of one does not say
    /// where in its cluster the block lies.
    ///
    /// The packets are those `read_tracks` of the same tracks gives, in
    /// the file's order. A cue point that leads to no block of its track
    /// fails the read, and `a_cue_point_led_astray` then says so: the
    /// count held and the Cues are wrong all the same, so a block may lie
    /// where no cue point leads. A caller that wants the track reads the
    /// file again without them. The reader sees no other track's blocks,
    /// so it meets no block before 0 as it reads
    /// (`look_as_blocks_are_read`). For a reader that has given no packet
    /// yet.
    ///
    /// It pays for a track of few blocks, such as subtitles. Each block
    /// costs a read of its cluster's start and one of its own, where the
    /// walk of a track of many blocks reads on from one to the next
    pub fn read_by_cues(&mut self, tracks: &[(u64, u64)]) -> Result<bool, Error> {
        let Some(cues) = self.cues else {
            return Ok(false);
        };

        let back = self.clusters.position();
        let input = &mut self.clusters.input.0;
        let data = read_placed(input, cues, MOST_HEAD_BYTES);
        input.seek(SeekFrom::Start(back))?;
        let data = match data {
            Ok(Some(data)) => data,
            Ok(None) | Err(Error::Format(_) | Error::Track { .. }) => return Ok(false),
            Err(Error::Io(error)) => return Err(Error::Io(error)),
        };
        let mut places = Vec::new();
        for (number, blocks) in tracks {
            // Cues that do not read are Cues that list nothing
            let Ok(Some(listed)) = cued_blocks_of(&data, *number) else {
                return Ok(false);
            };
            if listed.len() as u64 != *blocks {
                return Ok(false);
            }

            for (cluster, relative) in listed {
                let Some(cluster_at) = self.segment_data_at.checked_add(cluster) else {
                    return Ok(false);
                };
                places.push((cluster_at, relative, *number));
            }
        }
        // a place two tracks are said to lie at is one block's alone
        places.sort_unstable();
        let shared = |pair: &[(u64, u64, u64)]| (pair[0].0, pair[0].1) == (pair[1].0, pair[1].1);
        if places.windows(2).any(shared) {
            return Ok(false);
        }

        let numbers: Vec<u64> = tracks.iter().map(|(number, _)| *number).collect();
        self.reading.read_tracks(&numbers);
        self.by_cues = Some(ByCues {
            places,
            read: 0,
            cluster: None,
            block_reads: numbers.iter().map(|n| (*n, LANDING_READ)).collect(),
        });

        Ok(true)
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

    /// Whether a read failed because a cue point led to no block of its
    /// track. Only after `read_by_cues`
    pub fn a_cue_point_led_astray(&self) -> bool {
        self.led_astray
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
        if self.by_cues.is_some() {
            return self.fill_by_cues();
        }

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

    /// Reads the block the next cue point names, for a reader that goes by
    /// the cue points. Nothing is held past the last one
    fn fill_by_cues(&mut self) -> Result<(), Error> {
        let Some(cues) = &mut self.by_cues else {
            return Ok(());
        };
        let Some(&(cluster_at, relative, track)) = cues.places.get(cues.read) else {
            self.clusters.end();
            return Ok(());
        };
        let reach = cues.reach(cues.read);
        cues.read += 1;

        let why = match self.cued_block(cluster_at, relative, track, reach) {
            Ok(block) => return self.reading.hold(block, &self.clusters.held),
            Err(Stop::Io(error)) => return Err(Error::Io(error)),
            Err(Stop::CutShort) => "the file ends there".to_owned(),
            Err(Stop::Damaged(reason)) => reason,
        };
        self.led_astray = true;

        Err(Error::Track {
            number: track,
            reason: format!("has a cue point that leads to no block of it: {why}"),
        })
    }

    /// The block of `track` that starts `relative` bytes into the data of
    /// the cluster at byte `cluster_at`, read. Fails where no block of the
    /// track starts there. The read of the block asks the input for
    /// `reach` bytes
    fn cued_block(
        &mut self,
        cluster_at: u64,
        relative: u64,
        track: u64,
        reach: usize,
    ) -> Result<Block, Stop> {
        let entered = self.by_cues.as_ref().and_then(|cues| cues.cluster);
        let data_at = match entered.filter(|(at, _)| *at == cluster_at) {
            Some((_, data_at)) => data_at,
            None => {
                self.restart_at(cluster_at)?;
                // the cluster's header and Timestamp, and the block with
                // them where one buffer holds both
                let with_block = usize::try_from(relative)
                    .ok()
                    .and_then(|ahead| ahead.checked_add(reach + MOST_HEADER_BYTES as usize));
                let asked = with_block.filter(|bytes| *bytes <= READ_BUFFER);
                self.clusters.input.0.get_mut().next_at_most = asked.unwrap_or(LANDING_READ);
                let data_at = self.clusters.enter_cluster()?;
                if let Some(cues) = &mut self.by_cues {
                    cues.cluster = Some((cluster_at, data_at));
                }
                data_at
            }
        };
        let outside = || Stop::Damaged("it lies past what a file holds".to_owned());
        let block_at = data_at.checked_add(relative).ok_or_else(outside)?;
        self.clusters.pass_over_in_cluster_to(block_at)?;

        // a block the buffer holds is no read of the input, so the bound
        // is taken off again behind it
        self.clusters.input.0.get_mut().next_at_most = reach;
        let read = self.clusters.next(&mut |found| match found.track == track {
            true => Take::Read,
            false => Take::Stop,
        });
        self.clusters.input.0.get_mut().next_at_most = usize::MAX;
        let took = self.clusters.position().saturating_sub(block_at);
        if let Some(cues) = &mut self.by_cues {
            cues.took(track, took);
        }
        self.reached = self.reached.max(self.clusters.position());
        match read? {
            Some(block) if self.clusters.element_at() == block_at => Ok(block),
            _ => Err(Stop::Damaged("something else lies there".to_owned())),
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
    /// Damage goes on at the next cluster after it. A size that is damaged
    /// goes on at the element the walk holds, and leaves nothing out
    fn stopped(&mut self, stop: Stop) -> Result<(), Error> {
        let at = self.clusters.element_at();
        if let (Stop::Damaged(reason), Some(held)) = (&stop, self.clusters.held_at()) {
            self.warnings.push(Warning::DamagedSize {
                at: held,
                reason: reason.clone(),
            });
            return Ok(());
        }

        let reason = match stop {
            Stop::Io(error) => return Err(Error::Io(error)),
            Stop::CutShort => None,
            Stop::Damaged(reason) => Some(reason),
        };

        // an element that says it runs past the file's end is the cut-off
        // end of the file only when no cluster follows it. Where one does,
        // a damaged size said so
        let resumed_at = next_cluster_start(&mut self.clusters.input.0, at + 1)?;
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
}
