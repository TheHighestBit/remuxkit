//! What the carry in the mux reads for a bake, and which step writes the
//! extraction of a bake: the HDR10+ the bake measured, and a bake kept in
//! WebM

use std::path::{Path, PathBuf};

use super::bake_tests::{
    baking, compiled, edit_video_intents, film, rated_film, steps, the_baking, the_mux,
};
use crate::spec::{Destination, DvTarget, Extraction, Hdr10Plus, PeakSource, RpuSource, TrackRef};
use crate::testing::svt_av1_encode;

const VIDEO: TrackRef = TrackRef::input(0);

/// A bake measures the HDR10+ of the picture it composes where the job
/// makes the RPUs of a measurement. The carry in the mux writes that
/// measurement into the baked frames, ahead of the HDR10+ JSON the job
/// names. validate refuses such a job, as it refuses every bake of made
/// RPUs (`SpecError::BakeForeignRpus`). The plan holds all the same
#[test]
fn the_hdr10plus_a_bake_measures_goes_ahead_of_the_jobs_json() {
    let probe = film();
    let named = PathBuf::from("named.json");
    let mut spec = baking(&probe, DvTarget::Keep, Some(Hdr10Plus::File(named.clone())));
    edit_video_intents(&mut spec, |set| {
        set.dolby_vision.as_mut().unwrap().source = RpuSource::MeasuredHdr10Plus {
            peak: PeakSource::default(),
        };
    });

    let graph = compiled(&spec, &probe);
    let carry = the_baking(&graph).carry.as_ref().expect("a carry");
    let read = carry.hdr10plus_in.clone().expect("a JSON");
    let order = graph.order().unwrap();
    assert!(graph[order[0]].writes.contains(&read), "{read:?}");
    assert_ne!(read, named);
}

/// A bake kept in a WebM file carries no RPU, which WebM does not hold. So
/// the bake writes the track's extraction itself, as a bake whose frames
/// nothing changes does. The mux reads that file as the bake's stream, and
/// no tap writes it again
#[test]
fn a_bake_kept_in_webm_writes_its_extraction_itself() {
    let rated = rated_film();
    let mut spec = baking(&rated, DvTarget::Profile81, None);
    edit_video_intents(&mut spec, |set| set.encode = Some(svt_av1_encode()));
    spec.destination = Destination::new_file("out.webm");
    spec.extracts = vec![Extraction::track(VIDEO, "out.ivf")];

    let graph = compiled(&spec, &rated);
    assert_eq!(steps(&graph), ["bake (ffmpeg)", "remux (remuxkit)"]);
    assert!(the_mux(&graph).webm);
    assert_eq!(the_mux(&graph).tracks[0].tap, None);
    assert_eq!(the_baking(&graph).stream.path(), Path::new("out.ivf"));
}
