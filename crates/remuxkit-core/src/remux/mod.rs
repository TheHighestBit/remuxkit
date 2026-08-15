//! Remux is a compiler: [`RemuxSpec`] is the declarative intent document,
//! mkvmerge is the backend
//!
//! ```text
//! MediaInfo ──> RemuxSpec ──> validate ──> mkvmerge args ──> Job ──> verify
//!  (probe)      (intent)      (pure)        (pure)          (tools)  (probe again)
//! ```

mod args;
mod spec;

pub use args::to_mkvmerge_args;
pub use spec::{Edit, RemuxSpec, SpecError, TrackKind, TrackSelection};
