// Proving that a measurement holding wgpu's types is Send takes rustc past
// its default depth of 128
#![recursion_limit = "256"]

pub mod backends;
pub mod changes;
pub(crate) mod copy;
pub mod cover;
pub(crate) mod dovi;
pub mod error;
pub mod estimate;
pub(crate) mod fel;
pub(crate) mod gpu_stream;
pub(crate) mod hdr10plus_measure;
pub mod job;
pub mod languages;
pub(crate) mod local;
pub(crate) mod matroska;
pub mod measure_child;
pub(crate) mod mp4;
pub mod ops;
pub mod plan;
pub mod probe;
pub(crate) mod raw_frames;
pub mod span;
pub mod spec;
pub(crate) mod static_hdr10;
#[cfg(feature = "test-util")]
#[doc(hidden)]
pub mod testing;
pub mod tools;
pub mod warnings;
