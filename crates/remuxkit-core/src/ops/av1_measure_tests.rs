use std::path::Path;

use super::av1_conversion_route_tests::{plan_of, tone_synced};
use super::av1_conversion_tests::converting_spec;
use crate::spec::{
    Destination, Extraction, Hdr10Plus, Intents, RemuxSpec, TrackRef, TrackTransform, VideoIntents,
};
use crate::testing::{green_mile_in_av1, green_mile_in_ivf, plan_context};

const VIDEO: TrackRef = TrackRef::input(0);

/// The intents that measure the track's HDR10+
fn measured() -> VideoIntents {
    VideoIntents {
        hdr10plus: Some(Hdr10Plus::Measured),
        ..VideoIntents::default()
    }
}

/// A measurement of the AV1 `green-mile` decodes it as AV1, as each plan's
/// measure line says: in the copy, on mkvmerge's route beside a synced
/// audio track, and from an IVF file into IVF. The measured JSON goes into
/// the pass that writes the track
#[test]
fn the_plans_of_a_measurement_of_an_av1_track() {
    let green = green_mile_in_av1();
    let (input, output) = (Path::new("in.mkv"), Path::new("out.mkv"));
    let in_the_copy = converting_spec(&green, input, output, measured());
    assert_eq!(in_the_copy.validate(&plan_context(&green)), Ok(()));
    insta::assert_snapshot!("av1-measured-in-the-copy", plan_of(&in_the_copy, &green));

    let mut synced = in_the_copy;
    synced.transforms.push(tone_synced());
    assert_eq!(synced.validate(&plan_context(&green)), Ok(()));
    insta::assert_snapshot!("av1-measured-with-sync", plan_of(&synced, &green));

    let ivf = green_mile_in_ivf();
    let input = Path::new("in.ivf");
    let mut into_ivf = RemuxSpec::keeping_all_to(&ivf, input, Destination::Untouched);
    into_ivf.extracts.push(Extraction::track(VIDEO, "out.ivf"));
    into_ivf.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(measured()),
    }];
    assert_eq!(into_ivf.validate(&plan_context(&ivf)), Ok(()));
    insta::assert_snapshot!("ivf-measured-into-ivf", plan_of(&into_ivf, &ivf));
}
