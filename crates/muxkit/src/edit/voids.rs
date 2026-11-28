use std::io::{BufReader, Read, Seek};
use std::ops::ControlFlow;

use super::super::Error;
use super::super::chain::walk_chain;
use super::super::ebml::{Header, all_ones, void_header};
use super::super::id;
use super::super::layout::{Layout, Placed, passed_over};
use super::plan_overlay::PlanOverlay;
use super::writes::{Piece, Step, Write, in_one_block};

/// A stretch ahead of the first Cluster that becomes one Void. Voids and
/// old spans lie in it one after another, an old span at least
#[derive(Debug)]
struct FreeRun {
    start: u64,
    end: u64,
    /// Where each old span in it starts
    spans: Vec<u64>,
}

/// The writes that turn `old_spans` into Voids once `steps` are done.
///
/// An old span ahead of the first Cluster merges with the Voids and old
/// spans right beside it. The merged Void's header lies in one block, so a
/// torn write leaves the spans or the merged Void. Where it would not, each
/// span becomes a Void of its own
pub(super) fn void_writes<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    steps: &[Step],
    old_spans: &[Placed],
) -> Result<Vec<Write>, Error> {
    let front_end = layout.first_cluster.unwrap_or_else(|| layout.segment_end());
    let mut writes = Vec::new();
    let mut merged = Vec::new();
    if old_spans.iter().any(|old| old.at < front_end) {
        let mut overlay = PlanOverlay::reader(input, steps)?;
        let chain = front_chain(&mut overlay, layout.segment.data_at(), front_end)?;
        for run in free_runs(&chain, old_spans) {
            let Some(header) = void_header_within_block(run.start, run.end - run.start) else {
                continue;
            };

            writes.push(Write {
                at: run.start,
                pieces: vec![Piece::Bytes(header)],
            });
            merged.extend(run.spans);
        }
    }

    for old in old_spans.iter().filter(|old| !merged.contains(&old.at)) {
        writes.push(Write {
            at: old.at,
            pieces: vec![Piece::Bytes(void_header_in_block(old.at, old.len()))],
        });
    }

    Ok(writes)
}

/// The top-level elements from `from` up to `end`, one after another. The
/// walk stops at a Cluster, at an element of unknown size, and at one it
/// cannot read
pub(super) fn front_chain<R: Read + Seek>(
    input: &mut BufReader<R>,
    from: u64,
    end: u64,
) -> Result<Vec<Placed>, Error> {
    let mut chain = Vec::new();
    let walked = walk_chain(input, from, end, |_, element| {
        if element.header.size.is_none() || element.header.id == id::CLUSTER {
            return Ok(ControlFlow::Break(()));
        }

        chain.push(element);
        Ok(ControlFlow::Continue(()))
    });
    passed_over(walked.map(Some))?;

    Ok(chain)
}

/// The runs of Voids and of `old_spans` on `chain` that hold an old span
fn free_runs(chain: &[Placed], old_spans: &[Placed]) -> Vec<FreeRun> {
    let mut runs = Vec::new();
    let mut run: Option<FreeRun> = None;
    for element in chain {
        let old = old_spans.contains(element);
        if element.header.id != id::VOID && !old {
            runs.extend(run.take());
            continue;
        }

        let current = run.get_or_insert(FreeRun {
            start: element.at,
            end: element.at,
            spans: Vec::new(),
        });
        current.end = element.at + element.len();
        if old {
            current.spans.push(element.at);
        }
    }

    runs.extend(run);
    runs.retain(|run| !run.spans.is_empty());
    runs
}

/// A Void's header for `length` bytes at `at`. Its size field takes a
/// length that keeps the header in one block, where one does
pub(super) fn void_header_in_block(at: u64, length: u64) -> Vec<u8> {
    if let Some(header) = void_header_within_block(at, length) {
        return header;
    }

    let shortest = (1..=8).find_map(|size_length| void_of(length, size_length));
    let mut bytes = Vec::new();
    shortest
        .unwrap_or_else(|| void_header(length))
        .write(&mut bytes);
    bytes
}

/// A Void's header for `length` bytes at `at` that lies in one block.
/// `None` when no length of its size field keeps it there
fn void_header_within_block(at: u64, length: u64) -> Option<Vec<u8>> {
    let header = (1..=8)
        .filter_map(|size_length| void_of(length, size_length))
        .find(|header| in_one_block(at, header.len() as u64))?;
    let mut bytes = Vec::new();
    header.write(&mut bytes);
    Some(bytes)
}

/// A Void's header for `length` bytes with a size field of `size_length`
/// bytes. `None` when the size does not fit the field
fn void_of(length: u64, size_length: u8) -> Option<Header> {
    let size = length.checked_sub(1 + u64::from(size_length))?;
    let header = Header {
        id: id::VOID,
        size: Some(size),
        size_length,
    };

    (size < all_ones(size_length)).then_some(header)
}
