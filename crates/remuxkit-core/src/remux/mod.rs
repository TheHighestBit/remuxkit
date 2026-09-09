//! Remux is a compiler: [`RemuxSpec`] is the declarative intent document,
//! mkvmerge is the backend
//!
//! ```text
//! MediaInfo ──> RemuxSpec ──> plan ────────> run ────────> verify
//!  (probe)      (intent)     (pure)     (the steps)    (probe again)
//! ```

mod args;
mod changes;
mod cover;
mod estimate;
pub mod extract;
mod plan;
mod propedit;
mod run;
mod spec;
mod verify;
mod warnings;

pub use args::to_mkvmerge_args;
pub use changes::{Change, attachment_name, changes, in_place_possible, quoted};
pub use cover::{CoverError, cover_mime, cover_name, cover_slot, is_cover_name};
pub use estimate::{Estimate, estimate};
pub use plan::{Plan, StepInfo, StepKind, plan};
pub use propedit::to_mkvpropedit_args;
pub use run::{Extracted, JobReport, RunningJob, Verification, run};
pub use spec::{
    AttachmentSelection, Destination, Edit, ExtractRef, Extraction, InvalidTrackRef, RemuxSpec,
    SpecError, TrackFlag, TrackKind, TrackRef, TrackSelection, same_path,
};
pub use verify::Divergence;
pub use warnings::{DURATION_TOLERANCE_SECS, Warning, warnings};
