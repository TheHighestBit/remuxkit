// Proving that a measurement holding wgpu's types is Send takes rustc past
// its default depth of 128
#![recursion_limit = "256"]

/// What remuxkit names itself in the files it writes: their MuxingApp,
/// their WritingApp and the app of their statistics tags
pub(crate) const APP: &str = concat!("remuxkit ", env!("CARGO_PKG_VERSION"));

/// The largest read buffer of a Matroska file whose tracks are read. A
/// remux of 3.2 GB outside the cache took 2.6 s with it on an NVMe SSD, and
/// 3.6 s through 64 KiB. On a SATA SSD it took 7.3 s and 8.4 s [measured]
pub(crate) const MATROSKA_READ_BUFFER: usize = 4 << 20;

pub mod backends;
pub mod bulk;
pub mod changes;
pub mod chapter_file;
pub mod cover;
pub(crate) mod dovi;
pub mod encoder_parameters;
pub mod error;
pub mod estimate;
pub(crate) mod extract;
pub(crate) mod fel;
pub(crate) mod gpu_stream;
pub(crate) mod hdr10plus_measure;
pub mod job;
pub mod languages;
pub mod last_picks;
pub(crate) mod local;
pub mod measure_child;
pub(crate) mod mp4;
pub(crate) mod mux;
pub mod ops;
pub(crate) mod opus_packet;
#[cfg(test)]
mod opus_packet_tests;
pub mod plan;
pub mod probe;
pub(crate) mod raw_frames;
pub mod span;
pub mod spec;
pub(crate) mod static_hdr10;
pub mod store;
#[cfg(feature = "test-util")]
#[doc(hidden)]
pub mod testing;
pub(crate) mod time_rounding;
pub mod tools;
pub(crate) mod vorbis_headers;
#[cfg(test)]
mod vorbis_headers_tests;
pub mod warnings;
pub(crate) mod watched;
