//! What a bulk edit decides for each of its files: one edit on the tracks
//! that stand for each other in many files. Everything here is worked out
//! from the probes and the specs alone

mod clashes;
#[cfg(test)]
mod clashes_tests;
mod goal;
#[cfg(test)]
mod goal_tests;
mod key;
mod losses;
#[cfg(test)]
mod losses_tests;
mod order;
#[cfg(test)]
mod order_tests;
mod reasons;
mod rows;
#[cfg(test)]
mod rows_tests;
mod shape;
#[cfg(test)]
mod shape_tests;
#[cfg(test)]
mod test_season;

pub use clashes::{Clash, FileUse, Job, clashes};
pub use goal::{DvGoal, DvOutcome, left_with, takes_rpu_edits, toward};
pub use key::{CopyFormat, RowFormat, RowKey, Twin, ordinal};
pub use losses::{FileLosses, Loss, losses};
pub use order::{OrderEvidence, SizeLine, SizeOrder, order_evidence};
pub use reasons::{Blocker, Refused, WhyNot, WhyNothing};
pub use rows::{BulkFile, Row, rows};
pub use shape::{OutputTrack, Shape, ShapeGroup, compare_shapes, output_shape};
