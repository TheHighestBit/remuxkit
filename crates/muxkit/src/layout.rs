use std::collections::HashSet;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::ops::ControlFlow;

use memchr::memmem;

use super::Error;
use super::chain::{segment_end, walk_chain};
use super::ebml::{Header, children};
use super::id::{self, Id};
use super::index::seek_entries;
use super::read::{read_data, seek_to, segment_child, skip, unknown_size};
use super::reader::Warning;
use super::reader::resync::walk_to_first_cluster_mending;

/// The largest SeekHead a read takes. One that lists every cluster of a
/// long film is a few hundred KiB
pub(super) const MOST_SEEK_HEAD_BYTES: u64 = 1 << 20;

/// How many SeekHeads a read follows. An edit in place can chain a second
/// SeekHead to the first when the first has no room left
const MOST_SEEK_HEADS: usize = 8;

/// How far from the end of a file its elements past the clusters are
/// looked for
const TAIL_BYTES: u64 = 5 << 20;

/// The elements the search of a file's end looks for
const SEARCHED: [Id; 6] = [
    id::INFO,
    id::TRACKS,
    id::CHAPTERS,
    id::CUES,
    id::ATTACHMENTS,
    id::TAGS,
];

/// An element's header and where it starts in the file
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Placed {
    pub(crate) at: u64,
    pub(crate) header: Header,
}

impl Placed {
    /// Where the element's data starts in the file
    pub(crate) fn data_at(&self) -> u64 {
        self.at + self.header.len() as u64
    }

    /// Where the element ends in the file. `None` for an unknown size
    pub(crate) fn end(&self) -> Option<u64> {
        self.data_at().checked_add(self.header.size?)
    }

    /// The bytes the element takes, its header included. Its header alone
    /// for an unknown size
    pub(crate) fn len(&self) -> u64 {
        self.header.len() as u64 + self.header.size.unwrap_or(0)
    }
}

/// Where an element the read stepped over starts and ends
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    start: u64,
    end: u64,
    id: Id,
    /// Whether the steps from it went on, element after element, to the end
    /// of the Segment
    reaches_end: bool,
}

/// An element of the file's last bytes, with where it starts among them
/// and the bytes it takes
#[derive(Debug, Clone, Copy)]
struct TailElement {
    at: usize,
    header: Header,
    length: u64,
}

/// A SeekHead and what it lists
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListedBySeekHead {
    pub(crate) seek_head: Placed,
    /// Each listed element's ID and its position. A position counts from
    /// the start of the Segment's data
    pub(crate) entries: Vec<(Id, u64)>,
}

/// Where the top-level elements of a Matroska file lie
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Layout {
    pub(crate) ebml: Placed,
    /// The Segment's size is `None` when unknown
    pub(crate) segment: Placed,
    /// The Segment's children that the read found, in file order. No
    /// Cluster is among them
    pub(crate) elements: Vec<Placed>,
    /// The same children in the order the read found them. A SeekHead's
    /// elements follow it, ahead of the elements after it in the file
    found: Vec<Placed>,
    /// Every SeekHead read, in the order they were followed. A malformed
    /// one is left out
    pub(crate) seek_heads: Vec<ListedBySeekHead>,
    /// Where the elements that only the search of the file's end found
    /// start. They are for reading alone. No edit writes them, moves them or
    /// starts from them
    searched: Vec<u64>,
    /// Where the first Cluster starts in the file
    pub(crate) first_cluster: Option<u64>,
    /// The file's length in bytes
    len: u64,
}

impl Layout {
    /// Where the top-level elements of the Matroska file on `input` lie.
    /// Fails when the file is not Matroska or cannot be read
    pub(crate) fn read<R: Read + Seek>(input: &mut BufReader<R>) -> Result<Layout, Error> {
        Layout::read_from(input, true, None)
    }

    /// `read` without the search of the file's end. It finds the elements
    /// ahead of the first Cluster and those the SeekHeads list
    pub(crate) fn read_listed<R: Read + Seek>(input: &mut BufReader<R>) -> Result<Layout, Error> {
        Layout::read_from(input, false, None)
    }

    /// `read`, for the reader of the clusters. Its walk to the first
    /// Cluster mends the damage it can (`walk_to_first_cluster_mending`).
    /// Returns the warnings of the walk
    pub(crate) fn read_mending<R: Read + Seek>(
        input: &mut BufReader<R>,
    ) -> Result<(Layout, Vec<Warning>), Error> {
        let mut warnings = Vec::new();
        let layout = Layout::read_from(input, true, Some(&mut warnings))?;

        Ok((layout, warnings))
    }

    /// `read`, with the search of the file's end when `search_tail`. The
    /// walk to the first Cluster mends what it can where `mending` takes its
    /// warnings
    fn read_from<R: Read + Seek>(
        input: &mut BufReader<R>,
        search_tail: bool,
        mending: Option<&mut Vec<Warning>>,
    ) -> Result<Layout, Error> {
        let len = input.seek(SeekFrom::End(0))?;
        input.seek(SeekFrom::Start(0))?;
        let not_matroska = || Error::Format("the input is not a Matroska file".to_owned());
        let ebml = Header::read(input)?.filter(|header| header.id == id::EBML);
        let ebml = Placed {
            at: 0,
            header: ebml.ok_or_else(not_matroska)?,
        };
        skip(input, ebml.header)?;

        let mut layout = Layout {
            ebml,
            segment: segment(input)?.ok_or_else(not_matroska)?,
            elements: Vec::new(),
            found: Vec::new(),
            seek_heads: Vec::new(),
            searched: Vec::new(),
            first_cluster: None,
            len,
        };
        match mending {
            Some(warnings) => walk_to_first_cluster_mending(&mut layout, input, warnings)?,
            None => layout.walk_to_first_cluster(input)?,
        }
        if search_tail {
            let stepped = layout.step_past_clusters(input)?;
            // a SeekHead may leave out an element past the clusters
            layout.search_tail(input, &stepped)?;
        }

        layout.elements = layout.found.clone();
        layout.elements.sort_by_key(|element| element.at);

        Ok(layout)
    }

    /// In file order
    pub(crate) fn first(&self, id: Id) -> Option<Placed> {
        self.elements.iter().copied().find(|e| e.header.id == id)
    }

    /// In file order
    pub(crate) fn all(&self, id: Id) -> impl Iterator<Item = Placed> {
        (self.elements.iter().copied()).filter(move |e| e.header.id == id)
    }

    /// The element `id` that stands for the file's where it holds several.
    /// It is the first that a SeekHead lists. Without one it is the first
    /// in file order. An edit that stops leaves its new element beside the
    /// old one, and a SeekHead lists one of the two
    pub(crate) fn listed_or_first(&self, id: Id) -> Option<Placed> {
        let listed = self.all(id).find(|element| self.is_listed(*element));

        listed.or_else(|| self.first(id))
    }

    pub(crate) fn is_searched(&self, element: Placed) -> bool {
        self.searched.contains(&element.at)
    }

    pub(crate) fn is_listed(&self, element: Placed) -> bool {
        let segment_data = self.segment.data_at();
        let mut entries = self.seek_heads.iter().flat_map(|read| &read.entries);
        entries.any(|&(id, position)| {
            id == element.header.id && segment_data.checked_add(position) == Some(element.at)
        })
    }

    /// Every element `id`, in the order the read found them
    pub(crate) fn all_as_found(&self, id: Id) -> impl Iterator<Item = Placed> {
        (self.found.iter().copied()).filter(move |e| e.header.id == id)
    }

    /// Where the Segment's data ends, the file's end at the latest
    pub(crate) fn segment_end(&self) -> u64 {
        segment_end(self.segment, self.len).min(self.len)
    }

    /// The file's length in bytes
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Notes the Segment's children from the start of its data up to its
    /// first Cluster, and follows each SeekHead among them. The walk stops
    /// at an element of unknown size, at one that cannot be read, and at the
    /// end of the Segment
    fn walk_to_first_cluster<R: Read + Seek>(
        &mut self,
        input: &mut BufReader<R>,
    ) -> Result<(), Error> {
        let mut followed = Vec::new();
        let walked = walk_chain(
            input,
            self.segment.data_at(),
            self.segment_end(),
            |input, element| {
                if element.header.id == id::CLUSTER {
                    self.first_cluster = Some(element.at);
                    return Ok(ControlFlow::Break(()));
                }

                self.note(element);
                if element.header.id == id::SEEK_HEAD {
                    self.follow_seek_head(input, element.at, &mut followed)?;
                }

                match element.end() {
                    Some(end) if end <= self.len => Ok(ControlFlow::Continue(())),
                    _ => Ok(ControlFlow::Break(())),
                }
            },
        );

        passed_over(walked.map(Some)).map(|_| ())
    }

    /// Reads the SeekHead at `at` and notes the elements it lists. Then
    /// follows the SeekHeads it lists, up to `MOST_SEEK_HEADS` in all.
    /// `followed` holds the SeekHeads read so far. None is read twice. A
    /// listed Cluster is not read. A SeekHead that is malformed or too large
    /// is passed over. So is an entry that names no element of its ID
    pub(crate) fn follow_seek_head<R: Read + Seek>(
        &mut self,
        input: &mut BufReader<R>,
        at: u64,
        followed: &mut Vec<u64>,
    ) -> Result<(), Error> {
        if followed.len() == MOST_SEEK_HEADS || followed.contains(&at) {
            return Ok(());
        }

        followed.push(at);

        let read = self.read_at(input, at, id::SEEK_HEAD, MOST_SEEK_HEAD_BYTES);
        let Some((seek_head, data)) = passed_over(read)? else {
            return Ok(());
        };
        let Ok(entries) = seek_entries(&data) else {
            return Ok(());
        };
        self.note(seek_head);

        let segment_data = self.segment.data_at();
        let placed = |position: u64| segment_data.checked_add(position);
        for &(target, position) in &entries {
            let Some(at) = placed(position) else {
                continue;
            };
            if matches!(target, id::SEEK_HEAD | id::CLUSTER) || self.is_noted(at) {
                continue;
            }

            if let Some(header) = passed_over(self.header_at(input, at, target))? {
                self.note(Placed { at, header });
            }
        }

        let listed_seek_heads: Vec<u64> = (entries.iter())
            .filter(|(target, _)| *target == id::SEEK_HEAD)
            .filter_map(|(_, position)| placed(*position))
            .collect();
        self.seek_heads
            .push(ListedBySeekHead { seek_head, entries });
        for at in listed_seek_heads {
            self.follow_seek_head(input, at, followed)?;
        }

        Ok(())
    }

    /// Steps from each listed element past the first Cluster to the next
    /// Cluster or the end of the Segment. Returns each element it met,
    /// Voids included. The steps end at an element of unknown size, and at
    /// one that cannot be a child of a Segment
    fn step_past_clusters<R: Read + Seek>(
        &self,
        input: &mut BufReader<R>,
    ) -> Result<Vec<Span>, Error> {
        let Some(first_cluster) = self.first_cluster else {
            return Ok(Vec::new());
        };

        let end = self.segment_end();
        let listed = (self.found.iter()).filter(|e| e.at > first_cluster && self.is_listed(**e));
        let mut spans: Vec<Span> = Vec::new();
        for from in listed {
            let stepped = spans.len();
            let walked = walk_chain(input, from.at, end, |_, element| {
                let next = element.end().filter(|next| *next <= end);
                let cluster = element.header.id == id::CLUSTER && element.at != from.at;
                match (next, cluster, segment_child(element.header.id)) {
                    (Some(next), false, true) => {
                        spans.push(Span {
                            start: element.at,
                            end: next,
                            id: element.header.id,
                            reaches_end: false,
                        });
                        Ok(ControlFlow::Continue(()))
                    }
                    _ => Ok(ControlFlow::Break(())),
                }
            });
            if passed_over(walked.map(Some))? == Some(end) {
                (spans[stepped..].iter_mut()).for_each(|span| span.reaches_end = true);
            }
        }

        Ok(spans)
    }

    /// Notes the elements a SeekHead would list among the file's last
    /// `TAIL_BYTES`. An element counts only when its data reads whole as
    /// children of its kind. When a chain of top-level elements runs from an
    /// element the read knows to the end of the Segment, the elements on it
    /// count. Else the search looks for the ID of each kind
    fn search_tail<R: Read + Seek>(
        &mut self,
        input: &mut BufReader<R>,
        stepped: &[Span],
    ) -> Result<(), Error> {
        let start = (self.len.saturating_sub(TAIL_BYTES)).max(self.segment.data_at());
        let end = self.segment_end();
        if start >= end || self.tail_is_known(stepped, start, end) {
            return Ok(());
        }

        input.seek(SeekFrom::Start(start))?;
        let mut tail = Vec::with_capacity((end - start) as usize);
        input.take(end - start).read_to_end(&mut tail)?;

        let known = (self.found.iter().map(|e| e.at)).chain(stepped.iter().map(|span| span.start));
        let mut anchors: Vec<usize> = known
            .filter(|at| (start..end).contains(at))
            .map(|at| (at - start) as usize)
            .collect();
        if start == self.segment.data_at() {
            anchors.push(0);
        }

        match chain_to_end(&tail, anchors) {
            Some(chain) => self.note_chain(&tail, start, chain),
            None => self.note_hits(&tail, start, stepped),
        }

        Ok(())
    }

    /// Whether the search of the bytes from `start` to `end` would note
    /// nothing, so they need no read. That is so when the first element the
    /// read knows among them was stepped from to the end of the Segment,
    /// and the read has noted every element on the way that a SeekHead
    /// would list. The search would walk that same chain, and note only
    /// what is not noted yet. It is so too when no known element starts
    /// among them and one stepped over holds them all, since a hit inside
    /// it is passed over
    fn tail_is_known(&self, stepped: &[Span], start: u64, end: u64) -> bool {
        // the search of a file this short starts at the Segment's data
        if start == self.segment.data_at() {
            return false;
        }

        let known = (self.found.iter().map(|e| e.at)).chain(stepped.iter().map(|span| span.start));
        let Some(first) = known.filter(|at| (start..end).contains(at)).min() else {
            return (stepped.iter()).any(|span| span.start < start && span.end == end);
        };

        let mut at = first;
        while at < end {
            let on_chain = |span: &&Span| span.start == at && span.reaches_end;
            let Some(span) = stepped.iter().find(on_chain) else {
                return false;
            };
            if SEARCHED.contains(&span.id) && !self.is_noted(span.start) {
                return false;
            }

            at = span.end;
        }

        true
    }

    /// Notes the elements of `chain` that read whole as their kind, as a
    /// read that stepped to them would. `tail` holds the file's bytes from
    /// `start`
    fn note_chain(&mut self, tail: &[u8], start: u64, chain: Vec<TailElement>) {
        for element in chain {
            let placed = Placed {
                at: start + element.at as u64,
                header: element.header,
            };
            if reads_whole(tail, element) && !self.is_noted(placed.at) {
                self.note(placed);
            }
        }
    }

    /// Notes each element of a kind a SeekHead would list in `tail`, the
    /// file's bytes from `start`, as found by the search alone. A hit inside
    /// an element `stepped` or the read noted is passed over, Voids
    /// included. So is one inside another hit
    fn note_hits(&mut self, tail: &[u8], start: u64, stepped: &[Span]) {
        let mut hits = Vec::new();
        for searched in SEARCHED {
            for at in memmem::find_iter(tail, &searched.to_be_bytes()) {
                let hit = whole_element(tail, at).filter(|hit| hit.header.id == searched);
                hits.extend(hit.filter(|hit| reads_whole(tail, *hit)));
            }
        }

        hits.sort_by_key(|hit| hit.at);
        let mut passed = 0;
        for hit in hits {
            let element = Placed {
                at: start + hit.at as u64,
                header: hit.header,
            };
            let in_stepped = (stepped.iter()).any(|s| s.start < element.at && element.at < s.end);
            if hit.at >= passed && !in_stepped && !self.lies_in_noted(element) {
                self.note(element);
                self.searched.push(element.at);
                passed = hit.at + hit.length as usize;
            }
        }
    }

    /// Whether `element` starts inside an element the read noted, or at one
    fn lies_in_noted(&self, element: Placed) -> bool {
        self.found.iter().any(|noted| {
            let end = noted.end().unwrap_or(noted.at);
            noted.at <= element.at && element.at < end.max(noted.at + 1)
        })
    }

    /// Adds `element` to the elements found, unless it is there
    pub(crate) fn note(&mut self, element: Placed) {
        if !self.found.contains(&element) {
            self.found.push(element);
        }
    }

    fn is_noted(&self, at: u64) -> bool {
        self.found.iter().any(|element| element.at == at)
    }

    /// The header at `at` on `input`. `None` when the file ends there or
    /// before. An element other than `target` is malformed
    fn header_at<R: Read + Seek>(
        &self,
        input: &mut BufReader<R>,
        at: u64,
        target: Id,
    ) -> Result<Option<Header>, Error> {
        if at >= self.len {
            return Ok(None);
        }

        seek_to(input, at)?;
        match Header::read(input)? {
            Some(header) if header.id == target => Ok(Some(header)),
            Some(header) => Err(Error::Format(format!(
                "element {:#x} lies where element {target:#x} is listed",
                header.id
            ))),
            None => Ok(None),
        }
    }

    /// The element `target` at `at` on `input` and its data, when the data
    /// takes at most `most` bytes
    fn read_at<R: Read + Seek>(
        &self,
        input: &mut BufReader<R>,
        at: u64,
        target: Id,
        most: u64,
    ) -> Result<Option<(Placed, Vec<u8>)>, Error> {
        let Some(header) = self.header_at(input, at, target)? else {
            return Ok(None);
        };
        let element = Placed { at, header };
        let data = read_placed(input, element, most)?;

        Ok(data.map(|data| (element, data)))
    }
}

/// The element at `at` in `bytes`, when its size is known and it ends
/// within `bytes`
fn whole_element(bytes: &[u8], at: usize) -> Option<TailElement> {
    let header = Header::parse(&bytes[at..]).ok()?;
    let length = (header.len() as u64).checked_add(header.size?)?;
    let fits = (at as u64).checked_add(length)? <= bytes.len() as u64;

    fits.then_some(TailElement { at, header, length })
}

/// Whether `element` of `tail` is of a kind a SeekHead would list, and its
/// data reads whole as children of that kind
fn reads_whole(tail: &[u8], element: TailElement) -> bool {
    let data = &tail[element.at + element.header.len()..element.at + element.length as usize];
    SEARCHED.contains(&element.header.id) && reads_as(element.header.id, data)
}

/// The chain of top-level elements that ends where `bytes` do. Each is a
/// child of a Segment of known size. The chain starts at the earliest of
/// `starts` that leads to the end. `None` when none does
fn chain_to_end(bytes: &[u8], mut starts: Vec<usize>) -> Option<Vec<TailElement>> {
    starts.sort_unstable();
    starts.dedup();

    // where a chain that failed went, so another that meets it fails at once
    let mut failed = HashSet::new();
    starts.into_iter().find_map(|start| {
        let mut chain: Vec<TailElement> = Vec::new();
        let mut at = start;
        while at < bytes.len() {
            let element = whole_element(bytes, at).filter(|e| segment_child(e.header.id));
            let Some(element) = element.filter(|_| !failed.contains(&at)) else {
                failed.extend(chain.iter().map(|element| element.at));
                failed.insert(at);
                return None;
            };

            chain.push(element);
            at += element.length as usize;
        }

        Some(chain)
    })
}

/// Whether `data` reads whole as the children of an element `kind`. Each
/// child but Info's must be one its kind holds
fn reads_as(kind: Id, data: &[u8]) -> bool {
    let Ok(fields) = children(data) else {
        return false;
    };
    let held = match kind {
        id::TRACKS => id::TRACK_ENTRY,
        id::CHAPTERS => id::EDITION_ENTRY,
        id::CUES => id::CUE_POINT,
        id::ATTACHMENTS => id::ATTACHED_FILE,
        id::TAGS => id::TAG,
        _ => return !fields.is_empty(),
    };
    let child = |id: Id| matches!(id, id::CRC_32 | id::VOID) || id == held;

    fields.iter().any(|field| field.header.id == held)
        && fields.iter().all(|field| child(field.header.id))
}

/// The Segment that `input` reads next. Voids and CRC-32s ahead of it are
/// stepped over. `None` when another element comes first, or none
fn segment<R: Read + Seek>(input: &mut BufReader<R>) -> Result<Option<Placed>, Error> {
    loop {
        let at = input.stream_position()?;
        let Some(header) = Header::read(input)? else {
            return Ok(None);
        };
        match header.id {
            id::SEGMENT => return Ok(Some(Placed { at, header })),
            id::VOID | id::CRC_32 if header.size.is_some() => skip(input, header)?,
            _ => return Ok(None),
        }
    }
}

/// The data of `element`, when it is at most `most` bytes. `None` when it
/// is larger
pub(super) fn read_placed<R: Read + Seek>(
    input: &mut BufReader<R>,
    element: Placed,
    most: u64,
) -> Result<Option<Vec<u8>>, Error> {
    let size = (element.header.size).ok_or_else(|| unknown_size(element.header.id))?;
    if size > most {
        return Ok(None);
    }

    seek_to(input, element.data_at())?;
    read_data(input, element.header).map(Some)
}

/// `read`, with a malformed element passed over as `None`. An I/O error
/// still fails
pub(super) fn passed_over<T>(read: Result<Option<T>, Error>) -> Result<Option<T>, Error> {
    match read {
        Err(Error::Format(_)) => Ok(None),
        read => read,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::testing::{
        Element, cluster, ebml_header, matroska, seek_head, simple_block, track_entry,
    };

    /// The length of `elements`, written out
    fn written_len(elements: &[&Element]) -> u64 {
        (elements.iter())
            .map(|element| element.bytes().len() as u64)
            .sum()
    }

    fn layout_of(segment: Vec<Element>) -> Layout {
        layout_of_file(matroska(segment))
    }

    fn layout_of_file(bytes: Vec<u8>) -> Layout {
        Layout::read(&mut BufReader::new(Cursor::new(bytes))).unwrap()
    }

    fn ids(layout: &Layout) -> Vec<Id> {
        layout.elements.iter().map(|e| e.header.id).collect()
    }

    fn info() -> Element {
        Element::Master(
            id::INFO,
            vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
        )
    }

    fn tracks() -> Element {
        Element::Master(id::TRACKS, vec![track_entry(1, 101, Vec::new())])
    }

    fn clusters() -> Element {
        cluster(0, vec![simple_block(1, 0, &[1])])
    }

    /// Attachments holding a FileName of `name` alone
    fn attachments(name: &str) -> Element {
        let file = Element::Master(
            id::ATTACHED_FILE,
            vec![Element::Data(id::FILE_NAME, name.as_bytes().to_vec())],
        );
        Element::Master(id::ATTACHMENTS, vec![file])
    }

    #[test]
    fn the_elements_ahead_of_the_first_cluster_are_noted_with_their_places() {
        let void = Element::Data(id::VOID, vec![0; 20]);
        let listed = seek_head(&[(id::INFO, 0)]);
        let layout = layout_of(vec![
            listed.clone(),
            info(),
            void.clone(),
            tracks(),
            clusters(),
        ]);

        assert_eq!(
            ids(&layout),
            [id::SEEK_HEAD, id::INFO, id::VOID, id::TRACKS]
        );
        let segment_data = layout.segment.data_at();
        let tracks_at = segment_data + written_len(&[&listed, &info(), &void]);
        assert_eq!(layout.first(id::TRACKS).unwrap().at, tracks_at);
        let cluster_at = tracks_at + written_len(&[&tracks()]);
        assert_eq!(layout.first_cluster, Some(cluster_at));
        assert_eq!(layout.ebml.at, 0);
    }

    #[test]
    fn a_pointer_seek_head_leads_to_the_elements_past_the_clusters() {
        // the front SeekHead names only the second, which names Tracks and
        // Info past the clusters
        let first_len = written_len(&[&seek_head(&[(id::SEEK_HEAD, 0)])]);
        let second_at = first_len + written_len(&[&clusters()]);
        let listed = seek_head(&[(id::TRACKS, 0), (id::INFO, 0), (id::CLUSTER, 0)]);
        let tracks_at = second_at + written_len(&[&listed]);
        let info_at = tracks_at + written_len(&[&tracks()]);

        let layout = layout_of(vec![
            seek_head(&[(id::SEEK_HEAD, second_at)]),
            clusters(),
            seek_head(&[
                (id::TRACKS, tracks_at),
                (id::INFO, info_at),
                (id::CLUSTER, first_len),
            ]),
            tracks(),
            info(),
        ]);
        assert_eq!(
            ids(&layout),
            [id::SEEK_HEAD, id::SEEK_HEAD, id::TRACKS, id::INFO]
        );
        let segment_data = layout.segment.data_at();
        assert_eq!(layout.first(id::INFO).unwrap().at, segment_data + info_at);
        assert_eq!(layout.seek_heads.len(), 2);
        assert_eq!(layout.seek_heads[0].entries, [(id::SEEK_HEAD, second_at)]);
        assert_eq!(layout.seek_heads[1].seek_head.at, segment_data + second_at);
    }

    #[test]
    fn the_elements_a_seek_head_lists_are_found_before_the_elements_after_it() {
        let listed_len = written_len(&[&seek_head(&[(id::ATTACHMENTS, 0)])]);
        let front = [info(), attachments("front"), clusters()];
        let late_at = listed_len + front.iter().map(|e| e.bytes().len() as u64).sum::<u64>();
        let mut segment = vec![seek_head(&[(id::ATTACHMENTS, late_at)])];
        segment.extend(front);
        segment.push(attachments("late"));

        let layout = layout_of(segment);
        let segment_data = layout.segment.data_at();
        let as_found: Vec<u64> = layout.all_as_found(id::ATTACHMENTS).map(|a| a.at).collect();
        let front_at = segment_data + listed_len + written_len(&[&info()]);
        assert_eq!(as_found, [segment_data + late_at, front_at]);
        let in_file: Vec<u64> = layout.all(id::ATTACHMENTS).map(|a| a.at).collect();
        assert_eq!(in_file, [front_at, segment_data + late_at]);
    }

    #[test]
    fn an_entry_that_names_another_element_or_lies_past_the_file_is_passed_over() {
        let seeks_len = written_len(&[&seek_head(&[(id::TRACKS, 0), (id::TAGS, 0)])]);
        // the first entry points at the cluster
        let entries = [(id::TRACKS, seeks_len), (id::TAGS, u64::MAX - 1)];
        let layout = layout_of(vec![seek_head(&entries), clusters()]);
        assert_eq!(ids(&layout), [id::SEEK_HEAD]);
        assert_eq!(layout.seek_heads[0].entries, entries);
    }

    #[test]
    fn the_walk_stops_at_an_element_of_unknown_size() {
        let unsized_tags = Element::Unsized(id::TAGS, Vec::new());
        let layout = layout_of(vec![seek_head(&[]), info(), unsized_tags, tracks()]);
        assert_eq!(layout.first_cluster, None);
        // the search of the file's end finds Tracks
        assert_eq!(
            ids(&layout),
            [id::SEEK_HEAD, id::INFO, id::TAGS, id::TRACKS]
        );
    }

    #[test]
    fn a_file_without_a_seek_head_has_its_tail_searched() {
        let layout = layout_of(vec![info(), tracks(), clusters(), attachments("late")]);
        assert_eq!(
            ids(&layout),
            [id::INFO, id::TRACKS, id::ATTACHMENTS],
            "a listed element alone, past the cluster"
        );
        let attachments_at = layout.first(id::ATTACHMENTS).unwrap().at;
        let before = written_len(&[&info(), &tracks(), &clusters()]);
        assert_eq!(attachments_at, layout.segment.data_at() + before);
    }

    /// Counts the bytes read from a file
    struct Counted {
        file: Cursor<Vec<u8>>,
        read: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let read = self.file.read(buf)?;
            self.read.set(self.read.get() + read);
            Ok(read)
        }
    }

    impl Seek for Counted {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.file.seek(to)
        }
    }

    /// The IDs of the elements that only the search of the file's end
    /// found
    fn searched_ids(layout: &Layout) -> Vec<Id> {
        let searched = (layout.elements.iter()).filter(|e| layout.is_searched(**e));
        searched.map(|e| e.header.id).collect()
    }

    /// The layout of `bytes`, and how many bytes the read took
    fn counted_layout(bytes: Vec<u8>) -> (Layout, usize) {
        let read = std::rc::Rc::new(std::cell::Cell::new(0));
        let file = Cursor::new(bytes);
        let counted = Counted {
            file,
            read: read.clone(),
        };
        let layout = Layout::read(&mut BufReader::new(counted)).unwrap();

        (layout, read.get())
    }

    fn tags() -> Element {
        Element::Master(
            id::TAGS,
            vec![crate::testing::tag(Vec::new(), &[("A", "b")])],
        )
    }

    /// A file whose one cluster is longer than the tail a search reads,
    /// with Cues and Tags after it. Its SeekHead lists Info, Tracks and
    /// `listed` of the two
    fn file_with_a_long_cluster(listed: &[Id]) -> Vec<u8> {
        let long = cluster(
            0,
            vec![simple_block(1, 0, &vec![1; TAIL_BYTES as usize + 1000])],
        );
        let cues = Element::Master(id::CUES, vec![crate::testing::cue_point(0, 1, 0, None)]);
        let entries = |at: &dyn Fn(Id) -> u64| -> Vec<(Id, u64)> {
            let front = [(id::INFO, at(id::INFO)), (id::TRACKS, at(id::TRACKS))];
            let back = listed.iter().map(|id| (*id, at(*id)));
            front.into_iter().chain(back).collect()
        };
        let seek_head_len = written_len(&[&seek_head(&entries(&|_| 0))]);
        let info_at = seek_head_len;
        let tracks_at = info_at + written_len(&[&info()]);
        let cues_at = tracks_at + written_len(&[&tracks(), &long]);
        let tags_at = cues_at + written_len(&[&cues]);
        let at = |id: Id| match id {
            id::INFO => info_at,
            id::TRACKS => tracks_at,
            id::CUES => cues_at,
            _ => tags_at,
        };

        matroska(vec![
            seek_head(&entries(&at)),
            info(),
            tracks(),
            long,
            cues,
            tags(),
        ])
    }

    #[test]
    fn a_tail_whose_elements_the_seek_head_lists_is_not_read() {
        let (listed, read) = counted_layout(file_with_a_long_cluster(&[id::CUES, id::TAGS]));
        assert_eq!(
            ids(&listed),
            [id::SEEK_HEAD, id::INFO, id::TRACKS, id::CUES, id::TAGS]
        );
        assert!(read < 1 << 20, "{read} bytes read");
        assert_eq!(searched_ids(&listed), Vec::<Id>::new());

        // the search of the tail finds the same elements where no SeekHead lists them
        let (searched, read) = counted_layout(file_with_a_long_cluster(&[]));
        assert_eq!(ids(&searched), ids(&listed));
        assert!(read > TAIL_BYTES as usize, "{read} bytes read");
        assert_eq!(searched_ids(&searched), [id::CUES, id::TAGS]);
    }

    #[test]
    fn an_unlisted_element_on_the_chain_from_a_listed_one_is_noted() {
        let (layout, read) = counted_layout(file_with_a_long_cluster(&[id::CUES]));
        assert_eq!(
            ids(&layout),
            [id::SEEK_HEAD, id::INFO, id::TRACKS, id::CUES, id::TAGS]
        );
        assert!(read > TAIL_BYTES as usize, "{read} bytes read");
        assert_eq!(
            searched_ids(&layout),
            Vec::<Id>::new(),
            "the Tags are on the chain"
        );
    }

    #[test]
    fn voids_ahead_of_the_segment_are_stepped_over() {
        let mut bytes = ebml_header("matroska", 4, 8).bytes();
        bytes.extend(Element::Data(id::VOID, vec![0; 3]).bytes());
        bytes.extend(Element::Data(id::CRC_32, vec![0; 4]).bytes());
        bytes.extend(Element::Master(id::SEGMENT, vec![seek_head(&[]), info()]).bytes());
        assert_eq!(ids(&layout_of_file(bytes)), [id::SEEK_HEAD, id::INFO]);
    }

    #[test]
    fn a_file_that_is_not_matroska_fails() {
        let read = Layout::read(&mut BufReader::new(Cursor::new(b"RIFF....WAVE".to_vec())));
        assert!(matches!(read, Err(Error::Format(_))), "got: {read:?}");
    }
}
