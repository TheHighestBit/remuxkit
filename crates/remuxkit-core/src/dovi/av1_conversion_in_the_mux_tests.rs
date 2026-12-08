//! The conversion of an AV1 track, as the mux writes it

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use muxkit::{EntryEdits, check};

use super::convert::Summary;
use super::convert_av1_tests::matroska_hevc_twin;
use super::obu_tests::{
    av1c, delimiter, hidden, sequence_header, show_existing, shown, timed_sequence_header, unit,
};
use super::{
    Conversion, NalBuf, StreamFormat, TemporalUnitBuf, decoder_model_warning, from_hdr10plus_sei,
    rpu_info,
};
use crate::mux::{Mux, MuxedChapters, MuxedTrack, Source, mux};
use crate::spec::{ActiveArea, DolbyVision, DvTarget, Edit};
use crate::testing::av1::{
    DynamicMetadataObu, av1_units, hdr10plus_obu, matroska_av1, matroska_av1_codec_private,
    obu_of_rpu_nal, shown_frame_metadata,
};
use crate::testing::{
    self, hdr10plus_frame, hdr10plus_json, hdr10plus_json_averages, hdr10plus_sei, reading_pass,
    rpu_nal,
};

/// The fixtures whose RPUs the frames carry, one each
const RPU_FIXTURES: [&str; 3] = ["transformers", "pianist", "green-mile"];

/// The average maxRGB of each frame's HDR10+ metadata
const AVERAGES: [u32; 3] = [100, 200, 300];

/// The number and the UID of each track of `matroska_av1`'s file: the AV1
/// track 1, and the HEVC track 2
const AV1_TRACKS: &[(u64, u64)] = &[(1, 101), (2, 102)];

/// The L5 offsets each converted RPU takes
const OFFSETS: ActiveArea = ActiveArea::Offsets {
    left: 0,
    right: 0,
    top: 8,
    bottom: 8,
};

/// 8.1 with `OFFSETS`
pub(super) fn to_81_with_offsets() -> DolbyVision {
    DolbyVision {
        target: DvTarget::Profile81,
        active_area: Some(OFFSETS),
        ..DolbyVision::default()
    }
}

/// The RPU NAL of each frame
fn rpus() -> [NalBuf; 3] {
    RPU_FIXTURES.map(rpu_nal)
}

/// Three AV1 units of one frame each, and their av1C. Each unit holds its
/// frame's HDR10+ metadata, then its RPU, before its shown frame. The first
/// unit hides a frame, which the second shows. The av1C holds the first
/// unit's metadata beside the sequence header, as mkvmerge writes it from
/// IVF
pub(super) fn av1_film() -> (Vec<u8>, Vec<TemporalUnitBuf>) {
    let rpus = rpus();
    let (hdr10plus, rpu) = (
        |n: usize| hdr10plus_obu(AVERAGES[n]),
        |n: usize| obu_of_rpu_nal(&rpus[n]),
    );
    let units = vec![
        unit(&[
            delimiter(),
            sequence_header(),
            hidden(),
            hdr10plus(0),
            rpu(0),
            shown(),
        ]),
        unit(&[delimiter(), hdr10plus(1), rpu(1), show_existing()]),
        unit(&[delimiter(), hdr10plus(2), rpu(2), shown()]),
    ];
    let config = av1c(0, &[sequence_header(), hdr10plus(0), rpu(0)]);

    (config, units)
}

/// Writes `output` by the mux: the tracks of the Matroska file `input`
/// that `tracks` give by their number and their UID, in their order, with
/// track 1 converted by `conversion`. Returns the job's warnings
fn converted_by_the_mux(
    input: &Path,
    output: &Path,
    conversion: Conversion,
    tracks: &[(u64, u64)],
) -> Vec<String> {
    let kept = |&(number, uid): &(u64, u64)| MuxedTrack {
        source: 0,
        number,
        label: (number - 1).to_string(),
        uid,
        named: Some(uid),
        entry: EntryEdits::default(),
        sync: None,
        alone: false,
        tap: None,
        conversion: (number == 1).then(|| conversion.clone()),
    };
    let job = Mux {
        sources: vec![Source::Matroska(input.to_owned())],
        output: output.to_owned(),
        webm: false,
        tracks: tracks.iter().map(kept).collect(),
        title: Edit::Keep,
        chapters: MuxedChapters::Keep,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    };

    mux(
        &job,
        &testing::ffmpeg(),
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap()
}

/// The pass over track 1 of the Matroska file `input` that the mux runs,
/// with `dolby_vision`. It writes the RPU file and the HDR10+ JSON
/// `extracted`, when given
fn track_1_pass(
    input: &Path,
    dolby_vision: Option<DolbyVision>,
    extracted: Option<(PathBuf, PathBuf)>,
) -> Conversion {
    let (rpu_out, hdr10plus_out) = extracted.unzip();

    Conversion {
        dolby_vision,
        rpu_out,
        hdr10plus_out,
        ..reading_pass(input.to_owned(), StreamFormat::Matroska, Some(1))
    }
}

/// The mux converts each unit of an AV1 track with the pass of its
/// conversion, and takes the old metadata out of the av1C. Each unit keeps
/// its HDR10+ metadata, and its RPU is converted with the offsets in place
#[test]
fn the_mux_converts_each_av1_unit_and_leaves_no_old_metadata_in_the_av1c() {
    let dir = tempfile::tempdir().unwrap();
    let (input, output) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
    let (config, units) = av1_film();
    std::fs::write(&input, matroska_av1(&config, &units)).unwrap();
    let conversion = track_1_pass(&input, Some(to_81_with_offsets()), None);

    let warnings = converted_by_the_mux(&input, &output, conversion, AV1_TRACKS);
    assert_eq!(warnings, Vec::<String>::new());
    check(&output).unwrap();
    assert_eq!(
        matroska_av1_codec_private(&output),
        av1c(0, &[sequence_header()])
    );

    assert_each_frame_converted(&av1_units(&output));
}

/// Asserts that `units` are `av1_film`'s, each converted to 8.1 with
/// `OFFSETS`: its own HDR10+ metadata, then its RPU, before its shown frame
pub(super) fn assert_each_frame_converted(units: &[TemporalUnitBuf]) {
    let written = shown_frame_metadata(units);
    assert_eq!(written.len(), AVERAGES.len(), "one unit per frame");
    for (frame, metadata) in written.iter().enumerate() {
        let [
            DynamicMetadataObu::Hdr10Plus(hdr10plus),
            DynamicMetadataObu::Rpu(rpu),
        ] = &metadata[..]
        else {
            panic!("frame {frame} holds HDR10+, then an RPU: {metadata:?}");
        };
        let own = hdr10plus_sei(AVERAGES[frame]);
        assert_eq!(hdr10plus, &from_hdr10plus_sei(&own).unwrap());
        let rpu = rpu_info(rpu).unwrap();
        assert_eq!(rpu.profile, 8, "frame {frame}");
        assert_eq!(rpu.active_area, Some(OFFSETS.offsets()), "frame {frame}");
    }
}

/// The same RPUs and HDR10+ metadata in an HEVC track and in an AV1 track,
/// converted to 8.1 with L5 offsets in the mux, give the same RPU file and
/// the same JSON. No outside tool reads AV1 RPUs, so the HEVC pass is the
/// reference
#[test]
fn the_mux_writes_the_files_of_an_av1_track_that_its_hevc_twin_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let seis = AVERAGES.map(hdr10plus_sei);
    std::fs::write(path("hevc.mkv"), matroska_hevc_twin(&rpus(), &seis)).unwrap();
    let (config, units) = av1_film();
    std::fs::write(path("av1.mkv"), matroska_av1(&config, &units)).unwrap();

    let files = |name: &str| (path(&format!("{name}.bin")), path(&format!("{name}.json")));
    // the HEVC file's one track has UID 1
    for (name, tracks) in [("hevc", &[(1, 1)][..]), ("av1", AV1_TRACKS)] {
        let input = path(&format!("{name}.mkv"));
        let pass = track_1_pass(&input, Some(to_81_with_offsets()), Some(files(name)));
        converted_by_the_mux(&input, &path("out.mkv"), pass, tracks);
    }

    let read = |path: PathBuf| std::fs::read(path).unwrap();
    let (hevc_rpus, hevc_json) = files("hevc");
    let (av1_rpus, av1_json) = files("av1");
    assert!(read(av1_rpus) == read(hevc_rpus), "the RPU files differ");
    assert_eq!(hdr10plus_json_averages(&hevc_json), AVERAGES);
    assert_eq!(read(av1_json), read(hevc_json));
}

/// A stream that signals a decoder model counts metadata OBUs in a frame's
/// size. A mux whose pass makes units of such a track longer warns once,
/// and names the track
#[test]
fn a_mux_that_grows_units_under_a_decoder_model_warns_once_naming_the_track() {
    let dir = tempfile::tempdir().unwrap();
    let (input, output) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
    let json = dir.path().join("in.json");
    let frames: Vec<String> = AVERAGES.map(hdr10plus_frame).to_vec();
    std::fs::write(&json, hdr10plus_json(&frames)).unwrap();
    let units = vec![unit(&[delimiter(), shown()]); 3];
    let modelled = av1c(0, &[timed_sequence_header(Some(0), true)]);
    std::fs::write(&input, matroska_av1(&modelled, &units)).unwrap();

    let injecting = Conversion {
        name: "video #3".to_owned(),
        hdr10plus_in: Some(json.clone()),
        ..track_1_pass(&input, None, None)
    };
    let grown = Summary {
        grown_under_decoder_model: 3,
        ..Summary::default()
    };
    let warning = decoder_model_warning("video #3", &grown).expect("a warning");
    let warnings = converted_by_the_mux(&input, &output, injecting.clone(), AV1_TRACKS);
    assert_eq!(warnings, [warning]);

    // a stream without a model takes the same metadata without a word
    let unmodelled = av1c(0, &[timed_sequence_header(Some(0), false)]);
    std::fs::write(&input, matroska_av1(&unmodelled, &units)).unwrap();
    let warnings = converted_by_the_mux(&input, &output, injecting, AV1_TRACKS);
    assert_eq!(warnings, Vec::<String>::new());
}
