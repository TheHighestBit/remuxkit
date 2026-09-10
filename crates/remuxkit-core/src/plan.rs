use crate::changes::{Change, changes};
use crate::estimate::{Estimate, estimate};
use crate::ops::{Step, compile};
use crate::probe::MediaInfo;
use crate::spec::{RemuxSpec, SpecError};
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
    Remux,
    EditInPlace,
}

/// Always produces a plan: an invalid spec still has changes worth showing
/// beside its errors. `probes` holds one probe per source, the input's
/// first
pub fn plan(spec: &RemuxSpec, probes: &[MediaInfo]) -> Plan {
    Plan {
        changes: changes(spec, probes),
        steps: compile(spec, probes).iter().map(Step::info).collect(),
        estimate: estimate(spec, probes),
        errors: spec.validate(probes).err().unwrap_or_default(), // Note that this will stat the output path
        warnings: warnings(spec, probes),
    }
}
