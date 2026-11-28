//! A reader of Matroska files written from RFC 8794 and RFC 9559 alone. It
//! shares no code with muxkit, so a mistake the crate's writer and reader
//! have in common does not pass it. `schema.rs` is the element table of
//! RFC 9559 section 5, generated from the RFC's text

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::OnceLock;

#[path = "schema.rs"]
mod schema;
use schema::{Row, SCHEMA};

const EBML: u32 = 0x1A45DFA3;
const VOID: u32 = 0xEC;
const CRC_32: u32 = 0xBF;

/// The EBML header's elements, RFC 8794 section 11.2
#[rustfmt::skip]
const HEADER: &[Row] = &[
    Row { path: "/EBML", id: EBML, kind: "master", min: 1, max: 1, minver: 1, maxver: 0, length: 0, not_zero: false, unknown_size: false, has_default: false, recurring: false, recursive: false, section: "RFC 8794 11.2.1" },
    Row { path: "/EBML/EBMLVersion", id: 0x4286, kind: "uinteger", min: 1, max: 1, minver: 1, maxver: 0, length: 0, not_zero: true, unknown_size: false, has_default: true, recurring: false, recursive: false, section: "RFC 8794 11.2.2" },
    Row { path: "/EBML/EBMLReadVersion", id: 0x42F7, kind: "uinteger", min: 1, max: 1, minver: 1, maxver: 0, length: 0, not_zero: false, unknown_size: false, has_default: true, recurring: false, recursive: false, section: "RFC 8794 11.2.3" },
    Row { path: "/EBML/EBMLMaxIDLength", id: 0x42F2, kind: "uinteger", min: 1, max: 1, minver: 1, maxver: 0, length: 0, not_zero: false, unknown_size: false, has_default: true, recurring: false, recursive: false, section: "RFC 8794 11.2.4" },
    Row { path: "/EBML/EBMLMaxSizeLength", id: 0x42F3, kind: "uinteger", min: 1, max: 1, minver: 1, maxver: 0, length: 0, not_zero: true, unknown_size: false, has_default: true, recurring: false, recursive: false, section: "RFC 8794 11.2.5" },
    Row { path: "/EBML/DocType", id: 0x4282, kind: "string", min: 1, max: 1, minver: 1, maxver: 0, length: 0, not_zero: false, unknown_size: false, has_default: false, recurring: false, recursive: false, section: "RFC 8794 11.2.6" },
    Row { path: "/EBML/DocTypeVersion", id: 0x4287, kind: "uinteger", min: 1, max: 1, minver: 1, maxver: 0, length: 0, not_zero: true, unknown_size: false, has_default: true, recurring: false, recursive: false, section: "RFC 8794 11.2.7" },
    Row { path: "/EBML/DocTypeReadVersion", id: 0x4285, kind: "uinteger", min: 1, max: 1, minver: 1, maxver: 0, length: 0, not_zero: true, unknown_size: false, has_default: true, recurring: false, recursive: false, section: "RFC 8794 11.2.8" },
    Row { path: "/EBML/DocTypeExtension", id: 0x4281, kind: "master", min: 0, max: u32::MAX, minver: 1, maxver: 0, length: 0, not_zero: false, unknown_size: false, has_default: false, recurring: false, recursive: false, section: "RFC 8794 11.2.9" },
    Row { path: "/EBML/DocTypeExtension/DocTypeExtensionName", id: 0x4283, kind: "string", min: 1, max: 1, minver: 1, maxver: 0, length: 0, not_zero: false, unknown_size: false, has_default: false, recurring: false, recursive: false, section: "RFC 8794 11.2.10" },
    Row { path: "/EBML/DocTypeExtension/DocTypeExtensionVersion", id: 0x4284, kind: "uinteger", min: 1, max: 1, minver: 1, maxver: 0, length: 0, not_zero: true, unknown_size: false, has_default: false, recurring: false, recursive: false, section: "RFC 8794 11.2.11" },
];

fn rows() -> impl Iterator<Item = &'static Row> {
    HEADER.iter().chain(SCHEMA)
}

/// The schema's rows by what a read asks of them, made once
struct Index {
    by_path: HashMap<&'static str, &'static Row>,
    /// Each master's children, by the master's path
    children: HashMap<&'static str, Vec<&'static Row>>,
    /// The IDs the schema gives any element
    ids: HashSet<u32>,
}

fn index() -> &'static Index {
    static INDEX: OnceLock<Index> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut index = Index {
            by_path: HashMap::new(),
            children: HashMap::new(),
            ids: HashSet::new(),
        };
        for row in rows() {
            index.by_path.insert(row.path, row);
            index.ids.insert(row.id);
            let parents = index.children.entry(parent_of(row.path)).or_default();
            parents.push(row);
            // an element that may hold itself is a child of its own path too
            if row.recursive {
                index.children.entry(row.path).or_default().push(row);
            }
        }
        index
    })
}

/// The schema's children of the element at `parent`
fn children_of(parent: &str) -> &'static [&'static Row] {
    index().children.get(parent).map_or(&[], Vec::as_slice)
}

fn parent_of(path: &str) -> &str {
    &path[..path.rfind('/').unwrap_or(0)]
}

fn name_of(path: &str) -> &str {
    &path[path.rfind('/').map_or(0, |at| at + 1)..]
}

/// The schema's element `id` as a child of the element at `parent`
fn row_in(parent: &str, id: u32) -> Option<&'static Row> {
    children_of(parent).iter().copied().find(|row| row.id == id)
}

/// One element of the file
#[derive(Debug, Clone)]
pub struct Node {
    pub id: u32,
    /// Its path in the schema. Empty for an element the schema does not
    /// define where it lies
    pub path: &'static str,
    /// Where its Element ID starts in the file
    pub at: usize,
    pub data: Range<usize>,
    pub unknown_size: bool,
    pub children: Vec<Node>,
}

impl Node {
    pub fn name(&self) -> &'static str {
        name_of(self.path)
    }

    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.children
            .iter()
            .filter(move |child| child.name() == name)
    }

    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|child| child.name() == name)
    }

    pub fn bytes<'a>(&self, file: &'a [u8]) -> &'a [u8] {
        &file[self.data.clone()]
    }

    pub fn uint(&self, file: &[u8]) -> u64 {
        self.bytes(file)
            .iter()
            .fold(0, |value, byte| value << 8 | u64::from(*byte))
    }

    /// The value of a signed integer element (RFC 8794 7.1)
    pub fn int(&self, file: &[u8]) -> i64 {
        let bytes = self.bytes(file);
        let negative = bytes.first().is_some_and(|first| first & 0x80 != 0);
        let start: i64 = if negative { -1 } else { 0 };

        bytes
            .iter()
            .fold(start, |value, byte| value << 8 | i64::from(*byte))
    }

    pub fn text(&self, file: &[u8]) -> String {
        let bytes = self.bytes(file);
        let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..end]).into_owned()
    }

    pub fn uint_of(&self, name: &str, file: &[u8]) -> Option<u64> {
        self.child(name).map(|child| child.uint(file))
    }

    pub fn text_of(&self, name: &str, file: &[u8]) -> Option<String> {
        self.child(name).map(|child| child.text(file))
    }

    /// Every element below this one, itself first
    pub fn walk(&self) -> Vec<&Node> {
        let mut found = vec![self];
        for child in &self.children {
            found.extend(child.walk());
        }
        found
    }
}

/// A block as RFC 9559 sections 10.1 and 10.2 lay it out
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub track: u64,
    /// Its cluster's Timestamp plus its own, in Segment Ticks
    pub time: i64,
    /// A SimpleBlock's flag. A block in a BlockGroup is a Random Access
    /// Point when the group has no ReferenceBlock: "When a frame in a
    /// BlockGroup is not a RAP, the BlockGroup MUST contain at least a
    /// ReferenceBlock" (RFC 9559 10.4)
    pub keyframe: bool,
    /// A SimpleBlock's flag (RFC 9559 10.2)
    pub discardable: bool,
    pub invisible: bool,
    /// 0 for no lacing
    pub lacing: u8,
    /// What follows the block's header
    pub payload: Vec<u8>,
    /// The frames of the payload (RFC 9559 10.3). Empty for a lace that
    /// does not read
    pub frames: Vec<Vec<u8>>,
    /// BlockDuration, for a block in a BlockGroup that has one
    pub duration: Option<u64>,
    /// Each BlockMore of the group: its BlockAddID, which is 1 where it
    /// states none (RFC 9559 5.1.3.5.2.3), and its BlockAdditional
    pub additions: Vec<(u64, Vec<u8>)>,
    /// Each ReferenceBlock of the group, in Segment Ticks from the block
    pub references: Vec<i64>,
    /// DiscardPadding, in nanoseconds
    pub discard_padding: Option<i64>,
    pub codec_state: Option<Vec<u8>>,
    /// The group's other children but CRC-32 and Void, each as its whole
    /// element
    pub others: Vec<Vec<u8>>,
    /// Where its SimpleBlock or BlockGroup starts in its cluster's data
    pub relative: usize,
    /// Where its cluster starts in the Segment's data
    pub cluster: usize,
}

pub struct Document<'a> {
    pub file: &'a [u8],
    pub ebml: Node,
    pub segment: Node,
    /// Each rule of the RFCs the file breaks
    pub violations: Vec<String>,
    /// Each SHOULD of the RFCs the file does not follow
    pub advice: Vec<String>,
    max_id: usize,
    max_size: usize,
}

struct Head {
    id: u32,
    size: Option<u64>,
    len: usize,
}

/// An element's ID and size at `at`. RFC 8794 sections 4 to 6
fn head(file: &[u8], at: usize, max_id: usize, max_size: usize) -> Result<Head, String> {
    let cut = || format!("the file ends inside the header of the element at {at}");
    let first = *file.get(at).ok_or_else(cut)?;
    let id_len = first.leading_zeros() as usize + 1;
    if id_len > max_id {
        return Err(format!(
            "the Element ID at {at} takes {id_len} octets, past EBMLMaxIDLength (RFC 8794 5, 11.2.4)"
        ));
    }
    let id_bytes = file.get(at..at + id_len).ok_or_else(cut)?;
    let id = id_bytes.iter().fold(0u32, |v, b| v << 8 | u32::from(*b));
    let bits = 7 * id_len as u32;
    let data = u64::from(id) & ((1 << bits) - 1);
    // RFC 9559 4.2 makes 0x80 a legal ID, which RFC 8794 5 had reserved
    if (data == 0 && id != 0x80) || data == (1 << bits) - 1 {
        return Err(format!(
            "the Element ID {id:#X} at {at} has a VINT_DATA of all 0 or all 1 (RFC 8794 5, RFC \
             9559 4.2)"
        ));
    }
    if id_len > 1 && data < (1 << (bits - 7)) - 1 {
        return Err(format!(
            "the Element ID {id:#X} at {at} is not at its shortest length (RFC 8794 5)"
        ));
    }

    let size_at = at + id_len;
    let first = *file.get(size_at).ok_or_else(cut)?;
    let size_len = first.leading_zeros() as usize + 1;
    if size_len > max_size {
        return Err(format!(
            "the Element Data Size of {id:#X} at {at} takes {size_len} octets, past \
             EBMLMaxSizeLength (RFC 8794 6.1, 11.2.5)"
        ));
    }
    let size_bytes = file.get(size_at..size_at + size_len).ok_or_else(cut)?;
    let mut value = u64::from(first) & (0xFF >> size_len);
    for byte in &size_bytes[1..] {
        value = value << 8 | u64::from(*byte);
    }
    let unknown = value == (1 << (7 * size_len)) - 1;

    Ok(Head {
        id,
        size: (!unknown).then_some(value),
        len: id_len + size_len,
    })
}

impl<'a> Document<'a> {
    /// Reads `file` and notes every rule it breaks. Panics on a file
    /// without an EBML header and a Segment
    pub fn read(file: &'a [u8]) -> Document<'a> {
        let mut document = Document {
            file,
            ebml: Node {
                id: 0,
                path: "",
                at: 0,
                data: 0..0,
                unknown_size: false,
                children: Vec::new(),
            },
            segment: Node {
                id: 0,
                path: "",
                at: 0,
                data: 0..0,
                unknown_size: false,
                children: Vec::new(),
            },
            violations: Vec::new(),
            advice: Vec::new(),
            max_id: 4,
            max_size: 8,
        };

        let (top, _) = document.elements("", 0..file.len(), false);
        let mut top = top.into_iter().filter(|node| node.id != VOID);
        document.ebml = top.next().expect("the file starts with an EBML header");
        assert_eq!(
            document.ebml.id, EBML,
            "the file starts with an EBML header"
        );
        document.segment = top.next().expect("a Segment follows the EBML header");
        assert_eq!(document.segment.path, "/Segment");
        if let Some(more) = top.next() {
            document
                .violations
                .push(format!("an element {:#X} follows the Segment", more.id));
        }

        // the header's limits hold for the Segment (RFC 8794 11.2.4, 11.2.5)
        let limit = |name: &str, default: u64| {
            document.ebml.uint_of(name, file).unwrap_or(default) as usize
        };
        let (max_id, max_size) = (limit("EBMLMaxIDLength", 4), limit("EBMLMaxSizeLength", 8));
        for node in document.segment.walk() {
            let id_len = node
                .id
                .to_be_bytes()
                .iter()
                .skip_while(|b| **b == 0)
                .count();
            let size_len = node.data.start - node.at - id_len;
            if id_len > max_id || size_len > max_size {
                document.violations.push(format!(
                    "{} at {} has an ID of {id_len} octets and a size of {size_len}, past the \
                     EBML header's EBMLMaxIDLength {max_id} or EBMLMaxSizeLength {max_size} \
                     (RFC 8794 11.2.4, 11.2.5)",
                    node.path, node.at
                ));
            }
        }

        document.check_schema();
        document.check_positions();
        document
    }

    /// The elements of `range`, the data of the element at `parent`. With
    /// `unknown`, the parent's size is unknown, and it ends at the first
    /// element that cannot be its child (RFC 8794 6.2). Returns where the
    /// parent ends
    fn elements(
        &mut self,
        parent: &'static str,
        range: Range<usize>,
        unknown: bool,
    ) -> (Vec<Node>, usize) {
        let mut at = range.start;
        let mut nodes = Vec::new();
        while at < range.end {
            let head = match head(self.file, at, self.max_id, self.max_size) {
                Ok(head) => head,
                Err(reason) => {
                    self.violations.push(format!("in {parent}: {reason}"));
                    return (nodes, range.end);
                }
            };
            let global = matches!(head.id, VOID | CRC_32);
            let row = row_in(parent, head.id);
            let elsewhere = index().ids.contains(&head.id);
            if unknown && !global && row.is_none() && elsewhere {
                return (nodes, at);
            }

            let (path, kind) = match (head.id, row) {
                (VOID, _) => ("Void", "binary"),
                (CRC_32, _) => ("CRC-32", "binary"),
                (_, Some(row)) => (row.path, row.kind),
                (id, None) => {
                    self.violations.push(format!(
                        "an element {id:#X} at {at}, which RFC 9559 section 5 does not define \
                         inside {parent}"
                    ));
                    ("", "binary")
                }
            };
            let data_at = at + head.len;
            let node = match head.size {
                Some(size) => {
                    let end = data_at.saturating_add(size as usize);
                    if end > range.end {
                        self.violations.push(format!(
                            "{path} at {at} ends at {end}, past the end of {parent} at {} \
                             (RFC 8794 6.2)",
                            range.end
                        ));
                        return (nodes, range.end);
                    }
                    let children = match kind {
                        "master" => self.elements(path, data_at..end, false).0,
                        _ => Vec::new(),
                    };
                    Node {
                        id: head.id,
                        path,
                        at,
                        data: data_at..end,
                        unknown_size: false,
                        children,
                    }
                }
                None => {
                    if !row.is_some_and(|row| row.unknown_size) {
                        self.violations.push(format!(
                            "{path} at {at} has an unknown size, which its schema does not allow \
                             (RFC 8794 6.2)"
                        ));
                        return (nodes, range.end);
                    }
                    let (children, end) = self.elements(path, data_at..range.end, true);
                    Node {
                        id: head.id,
                        path,
                        at,
                        data: data_at..end,
                        unknown_size: true,
                        children,
                    }
                }
            };
            at = node.data.end;
            nodes.push(node);
        }

        (nodes, at)
    }

    /// The occurrence, type, range, version and CRC-32 rules
    fn check_schema(&mut self) {
        let file = self.file;
        let mut found = Vec::new();
        let mut highest: (u64, &str, &str) = (1, "", "");
        for node in self.ebml.walk().into_iter().chain(self.segment.walk()) {
            let Some(row) = index().by_path.get(node.path).copied() else {
                continue;
            };
            if row.minver > highest.0 && node.path.starts_with("/Segment") {
                highest = (row.minver, row.path, row.section);
            }

            let data = node.bytes(file);
            let wrong = match row.kind {
                "master" => None,
                "uinteger" | "integer" if data.len() > 8 => {
                    Some("takes more than 8 octets (RFC 8794 7.1, 7.2)")
                }
                "uinteger" if row.not_zero && node.uint(file) == 0 && !data.is_empty() => {
                    Some("is 0, outside its range")
                }
                "float" if ![0, 4, 8].contains(&data.len()) => {
                    Some("is not of 0, 4 or 8 octets (RFC 8794 7.3)")
                }
                "date" if ![0, 8].contains(&data.len()) => {
                    Some("is not of 0 or 8 octets (RFC 8794 7.6)")
                }
                "string" if !unpadded(data).iter().all(|b| (0x20..=0x7E).contains(b)) => {
                    Some("holds an octet outside 0x20 to 0x7E (RFC 8794 7.4)")
                }
                "utf-8" if std::str::from_utf8(unpadded(data)).is_err() => {
                    Some("is not UTF-8 (RFC 8794 7.5)")
                }
                "binary" if row.length != 0 && data.len() != row.length => {
                    Some("is not of its schema's length")
                }
                _ => None,
            };
            if let Some(wrong) = wrong {
                found.push(format!(
                    "{} at {} {wrong} (RFC 9559 {})",
                    node.path, node.at, row.section
                ));
            }
            if row.kind != "master" {
                continue;
            }

            // minOccurs and maxOccurs of each child the schema gives the master
            let own = |child: &&&Row| parent_of(child.path) == node.path;
            for child in children_of(node.path).iter().filter(own) {
                let those: Vec<&Node> = node.children.iter().filter(|c| c.id == child.id).collect();
                if those.is_empty() && child.min > 0 && !child.has_default {
                    found.push(format!(
                        "{} at {} has no {}, which is mandatory and has no default (RFC 9559 {}, \
                         RFC 8794 11.1.19)",
                        node.path,
                        node.at,
                        name_of(child.path),
                        child.section
                    ));
                }
                let same = those
                    .windows(2)
                    .all(|pair| pair[0].bytes(file) == pair[1].bytes(file));
                if those.len() as u64 > u64::from(child.max) && !(child.recurring && same) {
                    found.push(format!(
                        "{} at {} has {} {}, more than its maxOccurs of {} (RFC 9559 {})",
                        node.path,
                        node.at,
                        those.len(),
                        name_of(child.path),
                        child.max,
                        child.section
                    ));
                }
            }

            // RFC 8794 11.3.1: first in its parent, over the rest of the data
            for (n, crc) in node
                .children
                .iter()
                .enumerate()
                .filter(|(_, c)| c.id == CRC_32)
            {
                if n != 0 {
                    found.push(format!(
                        "the CRC-32 of {} at {} is not its first element (RFC 8794 11.3.1)",
                        node.path, node.at
                    ));
                    continue;
                }
                let rest = &file[crc.data.end..node.data.end];
                if crc.bytes(file) != crc32(rest).to_le_bytes() {
                    found.push(format!(
                        "the CRC-32 of {} at {} is not the one of its data (RFC 8794 11.3.1)",
                        node.path, node.at
                    ));
                }
            }
        }
        self.violations.extend(found);

        // an element without data has its default value, which is 1 for
        // both (RFC 8794 6, 11.2.7, 11.2.8)
        let declared = |name: &str| {
            let stated = self.ebml.child(name).filter(|node| !node.data.is_empty());
            stated.map_or(1, |node| node.uint(file))
        };
        let (version, read_version) = (declared("DocTypeVersion"), declared("DocTypeReadVersion"));
        if highest.0 > version {
            self.violations.push(format!(
                "DocTypeVersion is {version}, below the version {} of {} (RFC 9559 {}, and its \
                 section on Matroska versioning: DocTypeVersion MUST be equal to or greater than \
                 the highest version of any element present)",
                highest.0, highest.1, highest.2
            ));
        }
        if read_version > version {
            self.violations.push(format!(
                "DocTypeReadVersion {read_version} is above DocTypeVersion {version} (RFC 8794 11.2.8)"
            ));
        }
    }

    /// The Segment's children but its Voids
    pub fn top_level(&self) -> impl Iterator<Item = &Node> {
        self.segment.children.iter().filter(|node| node.id != VOID)
    }

    pub fn first(&self, name: &str) -> Option<&Node> {
        self.segment.child(name)
    }

    /// Where `node` starts in the Segment's data. RFC 9559 section 16
    pub fn segment_position(&self, node: &Node) -> usize {
        node.at - self.segment.data.start
    }

    /// Every block of the file, in file order
    pub fn blocks(&self) -> Vec<Block> {
        let file = self.file;
        let mut blocks = Vec::new();
        for cluster in self.segment.all("Cluster") {
            let timestamp = cluster.uint_of("Timestamp", file).unwrap_or(0) as i64;
            for child in &cluster.children {
                let (block, group) = match child.name() {
                    "SimpleBlock" => (child, None),
                    "BlockGroup" => match child.child("Block") {
                        Some(block) => (block, Some(child)),
                        None => continue,
                    },
                    _ => continue,
                };
                let simple = group.is_none();
                let data = block.bytes(file);
                // RFC 9559 10.1: the track number is a VINT, then a signed
                // 16-bit timestamp, then the flags
                let width = data[0].leading_zeros() as usize + 1;
                let mut track = u64::from(data[0]) & (0xFF >> width);
                for byte in &data[1..width] {
                    track = track << 8 | u64::from(*byte);
                }
                let relative = i16::from_be_bytes([data[width], data[width + 1]]);
                let flags = data[width + 2];
                let lacing = (flags >> 1) & 3;
                let payload = &data[width + 3..];
                let of_group = |name: &'static str| {
                    let children = group.into_iter().flat_map(|group| group.children.iter());
                    children.filter(move |child| child.name() == name)
                };
                let named = [
                    "Block",
                    "BlockAdditions",
                    "BlockDuration",
                    "ReferenceBlock",
                    "CodecState",
                    "DiscardPadding",
                ];
                let others = group.into_iter().flat_map(|group| group.children.iter());
                let others = others
                    .filter(|child| !named.contains(&child.name()))
                    .filter(|child| !matches!(child.id, VOID | CRC_32));
                blocks.push(Block {
                    track,
                    time: timestamp + i64::from(relative),
                    keyframe: match simple {
                        true => flags & 0x80 != 0,
                        false => of_group("ReferenceBlock").next().is_none(),
                    },
                    discardable: simple && flags & 0x01 != 0,
                    invisible: flags & 0x08 != 0,
                    lacing,
                    payload: payload.to_vec(),
                    frames: frames(payload, lacing).unwrap_or_default(),
                    duration: group.and_then(|group| group.uint_of("BlockDuration", file)),
                    additions: (of_group("BlockAdditions"))
                        .flat_map(|additions| additions.all("BlockMore"))
                        .filter_map(|more| {
                            let additional = more.child("BlockAdditional")?.bytes(file);
                            let id = more.uint_of("BlockAddID", file).unwrap_or(1);
                            Some((id, additional.to_vec()))
                        })
                        .collect(),
                    references: of_group("ReferenceBlock").map(|r| r.int(file)).collect(),
                    discard_padding: of_group("DiscardPadding").map(|d| d.int(file)).next(),
                    codec_state: (of_group("CodecState"))
                        .map(|state| state.bytes(file).to_vec())
                        .next(),
                    others: others
                        .map(|child| file[child.at..child.data.end].to_vec())
                        .collect(),
                    relative: child.at - cluster.data.start,
                    cluster: self.segment_position(cluster),
                });
            }
        }
        blocks
    }

    /// The rules of the positions and of the numbers that name another
    /// element
    fn check_positions(&mut self) {
        let file = self.file;
        let mut found = Vec::new();
        let mut advice = Vec::new();
        let at_position: HashMap<usize, &Node> = (self.segment.children.iter())
            .map(|node| (self.segment_position(node), node))
            .collect();
        let blocks = self.blocks();

        // RFC 9559 5.1.1.1.1, 5.1.1.1.2 and 16
        for seek in self
            .segment
            .all("SeekHead")
            .flat_map(|head| head.all("Seek"))
        {
            let (Some(id), Some(position)) =
                (seek.child("SeekID"), seek.uint_of("SeekPosition", file))
            else {
                continue;
            };
            let id = id.uint(file) as u32;
            match at_position.get(&(position as usize)) {
                Some(node) if node.id == id => {}
                Some(node) => found.push(format!(
                    "a Seek of {id:#X} has the Segment Position {position}, where {:#X} starts \
                     (RFC 9559 5.1.1.1.2, 16)",
                    node.id
                )),
                None => found.push(format!(
                    "a Seek of {id:#X} has the Segment Position {position}, where no Top-Level \
                     Element starts (RFC 9559 5.1.1.1.2, 16)"
                )),
            }
        }

        // RFC 9559 6.3: the first SeekHead is the Segment's first element
        // but a CRC-32, it references a second one, and together they
        // reference every Top-Level Element but the first SeekHead. No
        // muxer lists each Cluster, so a Cluster that is not listed is
        // advice here
        let seek_heads: Vec<&Node> = self.segment.all("SeekHead").collect();
        let listed: HashSet<(u32, usize)> = (seek_heads.iter())
            .flat_map(|head| head.all("Seek"))
            .filter_map(|seek| {
                let id = seek.child("SeekID")?.uint(file) as u32;
                Some((id, seek.uint_of("SeekPosition", file)? as usize))
            })
            .collect();
        if let Some(first) = seek_heads.first() {
            let leading = self.segment.children.iter().find(|node| node.id != CRC_32);
            if leading.is_some_and(|leading| leading.at != first.at) {
                found.push(format!(
                    "the first SeekHead, at {}, is not the first element of the Segment (RFC 9559 6.3)",
                    first.at
                ));
            }
            for node in self
                .segment
                .children
                .iter()
                .filter(|node| node.at != first.at)
            {
                if matches!(node.id, VOID | CRC_32)
                    || listed.contains(&(node.id, self.segment_position(node)))
                {
                    continue;
                }
                let unlisted = format!(
                    "no SeekHead references the {} at Segment Position {} (RFC 9559 6.3)",
                    node.name(),
                    self.segment_position(node)
                );
                match node.name() {
                    "Cluster" => advice.push(unlisted),
                    _ => found.push(unlisted),
                }
            }
        }

        // RFC 9559 5.1.5.1.1 to 5.1.5.1.2.3 and 22
        let mut cue_times = Vec::new();
        for point in self
            .segment
            .all("Cues")
            .flat_map(|cues| cues.all("CuePoint"))
        {
            let Some(time) = point.uint_of("CueTime", file) else {
                continue;
            };
            cue_times.push(time);
            for positions in point.all("CueTrackPositions") {
                let track = positions.uint_of("CueTrack", file);
                let (Some(track), Some(cluster)) =
                    (track, positions.uint_of("CueClusterPosition", file))
                else {
                    continue;
                };
                if !at_position
                    .get(&(cluster as usize))
                    .is_some_and(|node| node.name() == "Cluster")
                {
                    found.push(format!(
                        "the cue of track {track} at {time} has the CueClusterPosition {cluster}, \
                         where no Cluster starts (RFC 9559 5.1.5.1.2.2)"
                    ));
                    continue;
                }
                let in_cluster = blocks
                    .iter()
                    .filter(|block| block.cluster == cluster as usize);
                let mut named =
                    in_cluster.filter(|block| block.track == track && block.time == time as i64);
                match positions.uint_of("CueRelativePosition", file) {
                    Some(relative) if !named.any(|block| block.relative == relative as usize) => {
                        found.push(format!(
                            "the cue of track {track} at {time} has the CueRelativePosition \
                             {relative}, where no block of the track at that time starts (RFC \
                             9559 5.1.5.1.2.3)"
                        ));
                    }
                    None if named.next().is_none() => found.push(format!(
                        "the cue of track {track} at {time} names a Cluster without a block of \
                         the track at that time (RFC 9559 5.1.5.1.1, 22)"
                    )),
                    _ => {}
                }
            }
        }
        if !cue_times.is_sorted() {
            advice.push("the CuePoints are not sorted by CueTime (RFC 9559 22.1)".to_owned());
        }

        // RFC 9559 5.1.3.1 to 5.1.3.3
        let mut previous: Option<&Node> = None;
        for cluster in self.segment.all("Cluster") {
            let first = cluster.children.iter().find(|child| child.id != CRC_32);
            if first.is_some_and(|first| first.name() != "Timestamp") {
                advice.push(format!(
                    "the Timestamp of the Cluster at {} is not its first element (RFC 9559 5.1.3.1)",
                    cluster.at
                ));
            }
            let position = cluster.uint_of("Position", file);
            if position.is_some_and(|position| position as usize != self.segment_position(cluster))
            {
                found.push(format!(
                    "the Cluster at Segment Position {} has the Position {position:?} (RFC 9559 5.1.3.2)",
                    self.segment_position(cluster)
                ));
            }
            let before = previous.map(|previous| (previous.data.end - previous.at) as u64);
            let size = cluster.uint_of("PrevSize", file);
            if before.is_some() && size.is_some() && size != before {
                found.push(format!(
                    "the Cluster at {} has the PrevSize {size:?}, and the Cluster before it takes \
                     {before:?} octets (RFC 9559 5.1.3.3)",
                    cluster.at
                ));
            }
            previous = Some(cluster);
        }

        // RFC 9559 5.1.4.1.1 and 5.1.4.1.2: a block names its track by
        // TrackNumber, and a UID identifies one track
        let entries: Vec<&Node> = (self.segment.all("Tracks"))
            .flat_map(|tracks| tracks.all("TrackEntry"))
            .collect();
        let numbers: Vec<u64> = entries
            .iter()
            .filter_map(|e| e.uint_of("TrackNumber", file))
            .collect();
        let uids: Vec<u64> = entries
            .iter()
            .filter_map(|e| e.uint_of("TrackUID", file))
            .collect();
        // identical copies of Tracks may recur (RFC 8794 11.1.17)
        let tracks_copies = self.segment.all("Tracks").count().max(1);
        for (what, values) in [("TrackNumber", &numbers), ("TrackUID", &uids)] {
            let distinct: HashSet<&u64> = values.iter().collect();
            if distinct.len() * tracks_copies != values.len() {
                found.push(format!(
                    "two entries share a {what} (RFC 9559 5.1.4.1.1, 5.1.4.1.2)"
                ));
            }
        }
        if !entries.is_empty() {
            for block in &blocks {
                if !numbers.contains(&block.track) {
                    found.push(format!(
                        "a block at {} names track {}, which Tracks does not have (RFC 9559 5.1.4.1.1, 10.1)",
                        block.time, block.track
                    ));
                }
            }
        }

        // RFC 9559 5.1.8.1.1.3 to 5.1.8.1.1.6: a target's UID is one the
        // file has, or 0 for all
        let uids_of = |master: &str, entry: &str, uid: &str| -> HashSet<u64> {
            (self.segment.all(master))
                .flat_map(|node| node.walk())
                .filter(|node| node.name() == entry)
                .filter_map(|node| node.uint_of(uid, file))
                .collect()
        };
        let known = [
            (
                "TagTrackUID",
                uids.iter().copied().collect::<HashSet<u64>>(),
            ),
            (
                "TagAttachmentUID",
                uids_of("Attachments", "AttachedFile", "FileUID"),
            ),
            (
                "TagChapterUID",
                uids_of("Chapters", "ChapterAtom", "ChapterUID"),
            ),
            (
                "TagEditionUID",
                uids_of("Chapters", "EditionEntry", "EditionUID"),
            ),
        ];
        for targets in self
            .segment
            .all("Tags")
            .flat_map(|tags| tags.walk())
            .filter(|n| n.name() == "Targets")
        {
            for (name, known) in &known {
                for uid in targets.all(name).map(|node| node.uint(file)) {
                    if uid != 0 && !known.contains(&uid) {
                        found.push(format!("a Tag targets the {name} {uid}, which the file does not have (RFC 9559 5.1.8.1.1)"));
                    }
                }
            }
        }

        self.violations.extend(found);
        self.advice.extend(advice);
    }
}

/// The frames of a block's `payload`, laced as the LACING bits of its
/// flags say: 0 for none, 1 for Xiph, 2 for a fixed size, 3 for EBML (RFC
/// 9559 10.2 and 10.3). `None` for a lace that does not read
fn frames(payload: &[u8], lacing: u8) -> Option<Vec<Vec<u8>>> {
    if lacing == 0 {
        return Some(vec![payload.to_vec()]);
    }

    // the lacing head: the number of frames minus 1
    let count = usize::from(*payload.first()?) + 1;
    let mut at = 1;
    let mut sizes: Vec<usize> = Vec::new();
    match lacing {
        // Xiph (10.3.2): each size but the last as octets that add up, and
        // an octet under 255 ends a size
        1 => {
            for _ in 1..count {
                let mut size = 0;
                loop {
                    let octet = *payload.get(at)?;
                    at += 1;
                    size += usize::from(octet);
                    if octet < 255 {
                        break;
                    }
                }
                sizes.push(size);
            }
        }
        // fixed-size (10.3.4): the frames share what follows the head
        2 => {
            let all = payload.len() - 1;
            if !all.is_multiple_of(count) {
                return None;
            }
            sizes.resize(count - 1, all / count);
        }
        // EBML (10.3.3): the first size as a VINT, each next one as the
        // signed difference from the size before it. The signed number is
        // the VINT's minus 2^((7*n)-1)-1, n being the VINT's octets
        _ => {
            let mut size: i64 = 0;
            for n in 1..count {
                let first = *payload.get(at)?;
                // a VINT is of one to eight octets (RFC 8794 4), so its
                // first is not 0
                if first == 0 {
                    return None;
                }
                let octets = first.leading_zeros() as usize + 1;
                let vint = payload.get(at..at + octets)?;
                at += octets;
                let mut value = i64::from(first) & (0xFF >> octets);
                for octet in &vint[1..] {
                    value = value << 8 | i64::from(*octet);
                }
                match n {
                    1 => size = value,
                    _ => size += value - ((1 << (7 * octets - 1)) - 1),
                }
                sizes.push(usize::try_from(size).ok()?);
            }
        }
    }

    let mut frames = Vec::new();
    for size in sizes {
        frames.push(payload.get(at..at + size)?.to_vec());
        at += size;
    }
    // the last frame is what the others leave
    frames.push(payload.get(at..)?.to_vec());

    Some(frames)
}

/// `data` without the null octets that end it (RFC 8794 13)
fn unpadded(data: &[u8]) -> &[u8] {
    let end = data
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(data.len());
    &data[..end]
}

/// IEEE CRC-32, as RFC 8794 11.3.1 names it
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}
