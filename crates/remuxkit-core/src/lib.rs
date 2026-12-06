// Proving that a measurement holding wgpu's types is Send takes rustc past
// its default depth of 128
#![recursion_limit = "256"]

/// What remuxkit names itself in the files it writes: their MuxingApp,
/// their WritingApp and the app of their statistics tags
pub(crate) const APP: &str = concat!("remuxkit ", env!("CARGO_PKG_VERSION"));

/// What remuxkit decides for a Matroska file it copies: its own name, the
/// media type of each attached file, and an AV1 track's av1C without the
/// RPU and the HDR10+ metadata that mkvmerge copied into it
pub(crate) const CALLER: muxkit::copy::Caller<'static> = muxkit::copy::Caller {
    app: APP,
    media_type: cover::attachment_media_type,
    codec_private: dovi::copied_av1c,
};

pub mod backends;
pub mod changes;
pub(crate) mod copy;
pub mod cover;
pub(crate) mod dovi;
pub mod error;
pub mod estimate;
pub(crate) mod extract;
pub(crate) mod fel;
pub(crate) mod gpu_stream;
pub(crate) mod hdr10plus_measure;
pub mod job;
pub mod languages;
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
