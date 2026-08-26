use remuxkit_core::probe::{self, MediaInfo};

/// Assemble a `MediaInfo` from the core crate's recorded fixtures
pub(crate) fn fixture(name: &str) -> MediaInfo {
    let load = |doc: &str| {
        let path = format!(
            "{}/../remuxkit-core/tests/fixtures/{name}/{doc}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
    };

    probe::assemble(
        &load("metadata"),
        &[Some(&load("frames"))],
        Some(&load("mkvmerge")),
        Some(&load("mediainfo")),
    )
    .expect("fixture assembles")
}
