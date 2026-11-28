use std::io::{BufReader, Read, Seek};
use std::ops::ControlFlow;

use super::super::Error;
use super::super::chain::walk_chain;
use super::super::ebml::children;
use super::super::id;
use super::super::layout::{Layout, Placed, passed_over, read_placed};
use super::super::read::ends_cluster;
use super::writes::{Piece, Write};

/// The largest freed span whose data a cut reads to trust its size
const MOST_CHECKED_BYTES: u64 = 64 << 20;

/// A cut of the file back to `length`
#[derive(Debug)]
pub(super) struct SegmentCut {
    /// The Segment's new size, when it has a size
    pub(super) segment_shrunk: Option<Write>,
    /// The file's length after the cut
    pub(super) length: u64,
}

/// The cut of the spans of `freed` that end the file `layout` describes,
/// `len` bytes long. `None` when nothing may be cut. The Segment must end
/// the file, so nothing past it is lost
pub(super) fn dead_end_cut<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    freed: &[Placed],
    len: u64,
) -> Result<Option<SegmentCut>, Error> {
    let segment = layout.segment;
    let end = layout.segment_end();
    if segment.header.size.is_some() && end != len {
        return Ok(None);
    }

    let cut = start_of_dead_end(input, freed, end)?;
    if cut >= end {
        return Ok(None);
    }

    let segment_shrunk = segment.header.size.map(|_| {
        let mut bytes = Vec::new();
        segment
            .header
            .resized(cut - segment.data_at())
            .write(&mut bytes);
        Write {
            at: segment.at,
            pieces: vec![Piece::Bytes(bytes)],
        }
    });

    Ok(Some(SegmentCut {
        segment_shrunk,
        length: cut,
    }))
}

/// Where the file may be cut once the spans of `freed` are free. That is the
/// start of the earliest span from which only `freed` spans and Voids follow
/// up to `end`, the end of the Segment's data. `end` when there is none.
/// A span counts only when its data reads whole and holds no top-level
/// element, since one of a wrong size may hide a cluster
fn start_of_dead_end<R: Read + Seek>(
    input: &mut BufReader<R>,
    freed: &[Placed],
    end: u64,
) -> Result<u64, Error> {
    let mut whole = Vec::new();
    for span in freed {
        let inside = span.end().is_some_and(|span_end| span_end <= end);
        if inside && holds_no_top_level(input, *span)? {
            whole.push(*span);
        }
    }

    let mut cut = end;
    for span in &whole {
        if span.at >= cut {
            continue;
        }

        let mut free_to_the_end = true;
        let walked = walk_chain(input, span.at + span.len(), end, |_, element| {
            let free = element.header.id == id::VOID || whole.contains(&element);
            free_to_the_end &= free && element.header.size.is_some();
            match free_to_the_end {
                true => Ok(ControlFlow::Continue(())),
                false => Ok(ControlFlow::Break(())),
            }
        });
        let reached = passed_over(walked.map(Some))?;
        if free_to_the_end && reached == Some(end) {
            cut = span.at;
        }
    }

    Ok(cut)
}

/// Whether the data of `span` reads whole as children, none of them a
/// top-level element. False for data larger than `MOST_CHECKED_BYTES`
fn holds_no_top_level<R: Read + Seek>(
    input: &mut BufReader<R>,
    span: Placed,
) -> Result<bool, Error> {
    let Some(data) = read_placed(input, span, MOST_CHECKED_BYTES)? else {
        return Ok(false);
    };
    let Ok(fields) = children(&data) else {
        return Ok(false);
    };

    Ok(!fields.iter().any(|field| ends_cluster(field.header.id)))
}
