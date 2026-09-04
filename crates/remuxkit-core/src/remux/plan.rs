use std::ffi::OsString;

use super::args::to_mkvmerge_args;
use super::changes::{Change, changes};
use super::estimate::{Estimate, estimate};
use super::extract::to_mkvextract_args;
use super::propedit::to_mkvpropedit_args;
use super::spec::{Destination, RemuxSpec, SpecError};
use super::warnings::{Warning, warnings};
use crate::probe::MediaInfo;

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

/// One unit of work. Each step is implemented by that steps backend
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepInfo {
    pub title: String,
    /// The tool or library doing the work
    pub engine: &'static str,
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

/// An executable step; the frontends only ever see its [`StepInfo`]
pub(super) enum Step {
    /// Extracts tracks from one source file, which is the first of `args`
    Mkvextract {
        args: Vec<OsString>,
    },
    Mkvmerge {
        args: Vec<OsString>,
    },
    /// Edits the source file itself in-place
    Mkvpropedit {
        args: Vec<OsString>,
    },
    /// Purely to construct test scenarios easily
    #[cfg(test)]
    Script {
        script: String,
    },
}

/// The steps that realize `spec`, in order
pub(super) fn compile(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Step> {
    // the extractions first: a cancel during the long read is a clean
    // cancel even when the container step cannot be interrupted
    let mut steps: Vec<Step> = (0..=spec.extras.len())
        .map(|source| to_mkvextract_args(spec, source))
        .filter(|args| !args.is_empty())
        .map(|args| Step::Mkvextract { args })
        .collect();

    match &spec.destination {
        Destination::NewFile { .. } => steps.push(Step::Mkvmerge {
            args: to_mkvmerge_args(spec, probes),
        }),
        Destination::InPlace => steps.push(Step::Mkvpropedit {
            args: to_mkvpropedit_args(spec, probes),
        }),
        Destination::Untouched => {}
    }

    steps
}

impl Step {
    pub(super) fn info(&self) -> StepInfo {
        match self {
            Step::Mkvextract { .. } => StepInfo {
                title: "extract".to_owned(),
                engine: "mkvextract",
            },
            Step::Mkvmerge { .. } => StepInfo {
                title: "remux".to_owned(),
                engine: "mkvmerge",
            },
            Step::Mkvpropedit { .. } => StepInfo {
                title: "edit in place".to_owned(),
                engine: "mkvpropedit",
            },
            #[cfg(test)]
            Step::Script { .. } => StepInfo {
                title: "script".to_owned(),
                engine: "script",
            },
        }
    }
}
