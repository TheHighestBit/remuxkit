use crate::changes::{Change, changes};
use crate::estimate::{Estimate, estimate};
use crate::ops::compile;
use crate::ops::graph::anchor;
use crate::probe::MediaInfo;
use crate::spec::{HdrMetadataFiles, RemuxSpec, SpecError};
use crate::warnings::{Warning, warnings};

/// What a spec will do and how, for a frontend to show before it runs
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Output vs source: what will differ
    pub changes: Vec<Change>,
    pub steps: Vec<StepInfo>,
    pub estimate: Estimate,
    /// Why this cannot run yet; empty = runnable
    pub errors: Vec<SpecError>,
    /// Potential issues that won't stop the remux but may be worth addressing
    pub warnings: Vec<Warning>,
}

/// One tool run of the job
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepInfo {
    pub title: String,
    /// The tool or library doing the work
    pub engine: &'static str,
    pub kind: StepKind,
    /// Whether cancel may kill the tool mid-run
    pub interruptible: bool,
}

/// What a step does, for a frontend's wording
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Extract,
    Transform,
    Remux,
    EditInPlace,
}

/// Always produces a plan: an invalid spec still has changes worth showing
/// beside its errors. `probes` holds one probe per source, the input's
/// first, and `files` what the spec's metadata files were read to hold
pub fn plan(spec: &RemuxSpec, probes: &[MediaInfo], files: &HdrMetadataFiles) -> Plan {
    let graph = compile(spec, probes, anchor(spec));
    // Steps waiting on each other are a compiler bug.
    // Fail loudly in debug builds but for release builds let
    // the actual run fail later with a more useful error message
    let order = graph.order().unwrap_or_else(|cycle| {
        debug_assert!(false, "{cycle}");
        graph.indices().collect()
    });

    Plan {
        changes: changes(spec, probes, files),
        steps: order.into_iter().map(|ix| graph[ix].info()).collect(),
        estimate: estimate(spec, probes),
        errors: spec.validate(probes, files).err().unwrap_or_default(), // Note that this will stat the output path
        warnings: warnings(spec, probes),
    }
}
