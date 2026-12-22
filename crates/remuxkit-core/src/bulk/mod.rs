//! What a bulk edit decides for each of its files: one edit on the tracks
//! that stand for each other in many files. Everything here is worked out
//! from the probes and the specs alone

mod clashes;
#[cfg(test)]
mod clashes_tests;
mod goal;
#[cfg(test)]
mod goal_tests;
mod reasons;

pub use clashes::{Clash, FileUse, Job, clashes};
pub use goal::{DvGoal, DvOutcome, left_with, toward};
pub use reasons::{Blocker, Refused, WhyNot, WhyNothing};
