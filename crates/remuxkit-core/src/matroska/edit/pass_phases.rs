use std::io::{BufReader, Read, Seek, SeekFrom};

use super::super::Error;
use super::super::layout::{Layout, Placed};
use super::plan_overlay::PlanOverlay;
use super::segment_cut::{SegmentCut, dead_end_cut};
use super::voids::void_writes;
use super::writes::{Plan, Step, Write};

/// The writes of one pass of an edit, by phase, ahead of its Voids
#[derive(Debug, Default)]
pub(super) struct PassWrites {
    /// New values written over the old ones in their own bytes
    pub(super) values: Vec<Write>,
    /// Elements written where no reader sees them yet
    pub(super) free_space: Vec<Write>,
    /// Void headers that show the elements in rooms
    pub(super) shown: Vec<Write>,
    /// The Segment's size, grown over the elements appended past its end
    pub(super) segment_grown: Option<Write>,
    /// The rewrites of the SeekHeads
    pub(super) index: Vec<Write>,
}

impl PassWrites {
    /// How many writes come before the grown Segment's size
    pub(super) fn unlisted(&self) -> usize {
        self.values.len() + self.free_space.len() + self.shown.len()
    }
}

/// How a pass may cut the file once its old spans are free
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PassCut {
    /// The old spans that end the file go, where the Segment ends it
    DeadEnd,
    /// The file ends at this length, past the elements the pass appended
    /// over leftovers of a stopped edit
    To(u64),
}

/// The steps of a pass of the file `layout` describes, a sync after each
/// phase.
///
/// The values go first. The elements go into free space, and the Void
/// headers then show the ones in rooms. The grown Segment's size follows in
/// a phase of its own, so no SeekHead on the drive lists an element past
/// the Segment. Then come the SeekHeads, the Voids over `old_spans`, the
/// shrunk Segment's size and the cut
pub(super) fn pass_steps<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    writes: PassWrites,
    mut old_spans: Vec<Placed>,
    cut: PassCut,
) -> Result<Plan, Error> {
    let len = input.seek(SeekFrom::End(0))?;
    let mut plan = Plan::default();
    plan.add_phase(writes.values);
    plan.add_phase(writes.free_space);
    plan.add_phase(writes.shown);
    plan.add_phase(writes.segment_grown.into_iter().collect());
    plan.add_phase(writes.index);

    // the rooms the steps fill are no longer Voids by the cut
    let cut = match cut {
        PassCut::DeadEnd => {
            let mut overlay = PlanOverlay::reader(input, &plan.steps)?;
            dead_end_cut(&mut overlay, layout, &old_spans, len)?
        }
        PassCut::To(length) if length < len => Some(SegmentCut {
            segment_shrunk: None,
            length,
        }),
        PassCut::To(_) => None,
    };
    if let Some(cut) = &cut {
        old_spans.retain(|old| old.at < cut.length);
    }

    let voids = void_writes(input, layout, &plan.steps, &old_spans)?;
    plan.add_phase(voids);
    if let Some(cut) = cut {
        plan.add_phase(cut.segment_shrunk.into_iter().collect());
        plan.steps.push(Step::Truncate(cut.length));
    }

    Ok(plan)
}
