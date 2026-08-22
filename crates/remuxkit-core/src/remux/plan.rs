use std::ffi::OsString;

use super::args::to_mkvmerge_args;
use super::changes::{Change, changes};
use super::estimate::{Estimate, estimate};
use super::propedit::to_mkvpropedit_args;
use super::spec::{RemuxSpec, SpecError};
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
}

/// One unit of work. Each step is implemented by that steps backend
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepInfo {
    pub title: String,
    /// The tool or library doing the work
    pub engine: &'static str,
}

/// Always produces a plan: an invalid spec still has changes worth showing
/// beside its errors.
pub fn plan(spec: &RemuxSpec, probe: &MediaInfo) -> Plan {
    Plan {
        changes: changes(spec, probe),
        steps: compile(spec, probe).iter().map(Step::info).collect(),
        estimate: estimate(spec, probe),
        errors: spec.validate(probe).err().unwrap_or_default(), // Note that this will stat the output path
    }
}

/// An executable step; the frontends only ever see its [`StepInfo`]
pub(super) enum Step {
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
pub(super) fn compile(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<Step> {
    if spec.in_place() {
        vec![Step::Mkvpropedit {
            args: to_mkvpropedit_args(spec, probe),
        }]
    } else {
        vec![Step::Mkvmerge {
            args: to_mkvmerge_args(spec),
        }]
    }
}

impl Step {
    pub(super) fn info(&self) -> StepInfo {
        match self {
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
