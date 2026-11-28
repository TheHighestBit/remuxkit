//! What a size that lies costs a reader. A size field may claim far more
//! than the input holds, and a reader that believes it before the bytes
//! come can be made to ask for hundreds of megabytes by a hundred bytes.
//!
//! This is its own test binary: it counts every allocation of the process,
//! so it holds one test

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use muxkit::testing::{Element, block, ebml_header, track_entry};
use muxkit::{MatroskaFile, MatroskaStream};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
        PEAK.fetch_max(live, Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if size > layout.size() {
            let grown = size - layout.size();
            let live = LIVE.fetch_add(grown, Relaxed) + grown;
            PEAK.fetch_max(live, Relaxed);
        } else {
            LIVE.fetch_sub(layout.size() - size, Relaxed);
        }
        unsafe { System.realloc(pointer, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The most bytes held at once during `run`, over what was held before it
fn peak_of<T>(run: impl FnOnce() -> T) -> (T, usize) {
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let result = run();

    (result, PEAK.load(Relaxed).saturating_sub(before))
}

const SEGMENT: u32 = 0x1853_8067;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;

/// What a read of some hundred bytes may hold at once: the readers' buffers
/// and a megabyte of room ahead of the bytes that come
const MOST: usize = 4 << 20;

/// The start of a stream of one audio track, up to its first cluster
fn head() -> Vec<u8> {
    let info = Element::Master(INFO, vec![Element::uint(TIMESTAMP_SCALE, 1_000_000)]);
    let fields = vec![
        Element::uint(TRACK_TYPE, 2),
        Element::Data(CODEC_ID, b"A_AC3".to_vec()),
    ];
    let tracks = Element::Master(TRACKS, vec![track_entry(1, 101, fields)]);
    let head = [
        ebml_header("matroska", 4, 8),
        Element::Unsized(SEGMENT, vec![info, tracks]),
    ];

    head.iter().flat_map(Element::bytes).collect()
}

/// A Cluster of unknown size at 0, ahead of its children
const CLUSTER_START: [u8; 8] = [0x1F, 0x43, 0xB6, 0x75, 0xFF, 0xE7, 0x81, 0x00];

/// A four-byte size of 200 MiB
const SIZE_OF_200_MIB: [u8; 4] = [0x1C, 0x80, 0x00, 0x00];

#[test]
fn a_size_that_claims_more_than_the_input_holds_costs_what_the_input_holds() {
    // a SimpleBlock that says it holds 200 MiB, and holds a few bytes
    let mut lying_block = head();
    lying_block.extend(CLUSTER_START);
    lying_block.push(0xA3);
    lying_block.extend(SIZE_OF_200_MIB);
    lying_block.extend(block(1, 0, 0x80, b"a few bytes"));

    // a BlockGroup of 60 MiB whose BlockAdditions says the same of itself
    let mut lying_child = head();
    lying_child.extend(CLUSTER_START);
    lying_child.extend([0xA0, 0x13, 0xC0, 0x00, 0x00]);
    lying_child.extend(Element::Data(0xA1, block(1, 0, 0, b"a frame")).bytes());
    lying_child.extend([0x75, 0xA1, 0x13, 0xB0, 0x00, 0x00]);
    lying_child.extend(b"a few bytes");

    // Tags of 60 MiB ahead of the first cluster
    let mut lying_tags = head();
    lying_tags.extend([0x12, 0x54, 0xC3, 0x67, 0x13, 0xC0, 0x00, 0x00]);
    lying_tags.extend(b"a few bytes");

    // an EBML header of 255 MiB
    let mut lying_header = vec![0x1A, 0x45, 0xDF, 0xA3, 0x1F, 0xF0, 0x00, 0x00];
    lying_header.extend([0x42, 0x82, 0x84, b'w', b'e', b'b', b'm']);

    let cases = [
        ("a block", &lying_block),
        ("a child of a group", &lying_child),
        ("Tags", &lying_tags),
        ("an EBML header", &lying_header),
    ];
    for (name, bytes) in cases {
        // a stream cannot know where it ends, and has to fail, not grow
        let (read, peak) = peak_of(|| {
            let mut stream = MatroskaStream::open(&bytes[..])?;
            while stream.next_packet()?.is_some() {}
            Ok::<(), muxkit::Error>(())
        });
        assert!(
            read.is_err(),
            "{name}: a stream that ends inside an element"
        );
        assert!(peak <= MOST, "{name} in a stream: {peak} bytes held");

        // a file ends where it ends: what runs past it is a cut
        let (_, peak) = peak_of(|| {
            let Ok(mut file) = MatroskaFile::open(Cursor::new(&bytes[..])) else {
                return;
            };
            while let Ok(Some(_)) = file.next_packet() {}
        });
        assert!(peak <= MOST, "{name} in a file: {peak} bytes held");
    }
}
