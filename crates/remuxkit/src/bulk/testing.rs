//! Files for the tests of the bulk edit

use std::path::Path;

use remuxkit_core::probe::Track;
use remuxkit_core::testing::numbered_matroska_info;

use crate::files::{Files, Probe};

/// A rail with a file for each of `files`, which holds these tracks. They
/// are named `0.mkv`, `1.mkv` and on
pub fn rail(files: &[Vec<Track>]) -> Files {
    let mut rail = Files::default();
    for (at, tracks) in files.iter().enumerate() {
        let path = Path::new("m").join(format!("{at}.mkv"));
        let (id, _) = rail.open(path.clone());
        let probe = numbered_matroska_info(tracks.clone());
        rail.get_mut(id).unwrap().probe = Probe::ready(probe, &path);
    }

    rail
}
