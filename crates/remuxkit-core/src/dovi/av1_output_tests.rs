use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::av1_conversion_in_the_mux_tests::{
    assert_each_frame_converted, av1_film, to_81_with_offsets,
};
use super::convert::Summary;
use super::ivf::{IvfHeader, ivf_frame_times};
use super::obu_tests::{av1c, delimiter, shown, timed_sequence_header, unit};
use super::{
    Conversion, StreamFormat, TemporalUnit, convert, convert_with_warnings, decoder_model_warning,
};
use crate::spec::Hdr10Plus;
use crate::testing::av1::{IVF_HEADER, av1_units, matroska_av1_timed, write_ivf_at};
use crate::testing::{hdr10plus_frame, hdr10plus_json, reading_pass};

/// The times of `av1_film`'s blocks in milliseconds: 23.976 fps from 1 s
const FILM_MILLIS: [i16; 3] = [1000, 1042, 1083];

/// The frame rate a track declares when its DefaultDuration counts fields,
/// 47.952 fps for `FILM_MILLIS`. Every other step of it is empty
const FIELD_RATE: Option<(u32, u32)> = Some((48000, 1001));

/// `av1_film` as a Matroska file at `FILM_MILLIS`, written into `dir`. Its
/// AV1 track 1 has UID 101, and an HEVC track 2 without blocks is beside it
fn film_in_matroska(dir: &Path) -> PathBuf {
    let (config, units) = av1_film();
    let timed: Vec<(i16, TemporalUnit)> = (FILM_MILLIS.iter().copied())
        .zip(units.iter().map(Vec::as_slice))
        .collect();
    let path = dir.join("in.mkv");
    std::fs::write(&path, matroska_av1_timed(&config, &timed)).unwrap();

    path
}

/// The pass of `conversion` writing `format` to `output`
fn writing(conversion: Conversion, output: &Path, format: StreamFormat) -> Conversion {
    Conversion {
        output: Some(output.to_owned()),
        output_format: format,
        ..conversion
    }
}

/// What the pass of `conversion` counted, and its warnings
fn converted(conversion: &Conversion) -> (Summary, Vec<String>) {
    convert(conversion, &mut |_| {}, &AtomicBool::new(false)).unwrap()
}

/// The pass over the AV1 track of `input`, stored as `format`, at 8.1 with
/// L5 offsets. `track` names the track in a Matroska file
fn to_81(input: &Path, format: StreamFormat, track: Option<u64>) -> Conversion {
    Conversion {
        dolby_vision: Some(to_81_with_offsets()),
        picture: Some(probed_picture()),
        ..reading_pass(input.to_owned(), format, track)
    }
}

/// The picture size the probe reads from `av1_film`'s stream
fn probed_picture() -> (u32, u32) {
    (IVF_HEADER.width.into(), IVF_HEADER.height.into())
}

/// IVF of an AV1 track of a Matroska file takes its blocks' times, in the
/// steps of a rate they lie on at one frame per step. The track declares
/// 47.952 fps, on whose steps the frames leave every other step empty. The
/// file's header names 23.976 fps and the picture size the probe reads.
/// The earliest block takes its nearest step
#[test]
fn a_pass_writes_ivf_of_a_matroska_av1_track_at_a_rate_its_times_lie_on() {
    let dir = tempfile::tempdir().unwrap();
    let input = film_in_matroska(dir.path());
    let output = dir.path().join("out.ivf");
    let pass = to_81(&input, StreamFormat::Matroska, Some(1));
    let conversion = Conversion {
        frame_rate: FIELD_RATE,
        ..writing(pass, &output, StreamFormat::Ivf)
    };
    converted(&conversion);

    let (header, times) = ivf_frame_times(&output).unwrap();
    assert_eq!(header, IVF_HEADER);
    assert_eq!(times, [24, 25, 26]);
    assert_each_frame_converted(&av1_units(&output));

    // the header takes the probed size, whatever the track's entry says
    let padded = Conversion {
        picture: Some((IVF_HEADER.width.into(), 152)),
        ..conversion
    };
    converted(&padded);
    let (header, _) = ivf_frame_times(&output).unwrap();
    assert_eq!((header.width, header.height), (IVF_HEADER.width, 152));
}

/// IVF of an IVF input keeps the input's file header and each frame's time.
/// Only the units' metadata changes
#[test]
fn a_pass_writes_ivf_of_an_ivf_input_keeping_its_header_and_times() {
    let dir = tempfile::tempdir().unwrap();
    let (input, output) = (dir.path().join("in.ivf"), dir.path().join("out.ivf"));
    let (_, units) = av1_film();
    let header = IvfHeader {
        width: 1280,
        height: 720,
        rate: 30000,
        scale: 1001,
    };
    let times = [3, 5, 6];
    write_ivf_at(&input, header, &units, &times);

    let pass = to_81(&input, StreamFormat::Ivf, None);
    converted(&writing(pass, &output, StreamFormat::Ivf));

    assert_eq!(ivf_frame_times(&output).unwrap(), (header, times.to_vec()));
    assert_each_frame_converted(&av1_units(&output));
}

/// A pass that makes the units of a stream signalling a decoder model longer
/// warns once for the track, as it writes IVF from Matroska or from IVF
#[test]
fn every_output_of_an_av1_pass_warns_once_of_the_units_it_grows_under_a_decoder_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let json = path("in.json");
    let frames: Vec<String> = [1, 2, 3].map(hdr10plus_frame).to_vec();
    std::fs::write(&json, hdr10plus_json(&frames)).unwrap();
    let modelled = timed_sequence_header(Some(0), true);
    let units = [
        unit(&[delimiter(), modelled.clone(), shown()]),
        unit(&[delimiter(), shown()]),
        unit(&[delimiter(), shown()]),
    ];
    let timed: Vec<(i16, TemporalUnit)> = (0..).zip(units.iter().map(Vec::as_slice)).collect();
    let matroska = matroska_av1_timed(&av1c(0, &[modelled]), &timed);
    std::fs::write(path("in.mkv"), matroska).unwrap();
    write_ivf_at(&path("in.ivf"), IVF_HEADER, &units, &[0, 1, 2]);
    let grown = Summary {
        grown_under_decoder_model: 3,
        ..Summary::default()
    };
    let warning = decoder_model_warning("video #0", &grown).expect("a warning");

    let (matroska, ivf) = (StreamFormat::Matroska, StreamFormat::Ivf);
    for (input, format) in [("in.mkv", matroska), ("in.ivf", ivf)] {
        let injecting = Conversion {
            hdr10plus: Some(Hdr10Plus::File(json.clone())),
            hdr10plus_in: Some(json.clone()),
            frame_rate: Some((1000, 1)),
            picture: Some(probed_picture()),
            ..reading_pass(path(input), format, None)
        };
        let conversion = writing(injecting, &path("out.ivf"), ivf);
        let cancel = AtomicBool::new(false);
        let warnings = convert_with_warnings(&conversion, &mut |_| {}, &cancel).unwrap();
        let warned = warnings.iter().filter(|w| **w == warning).count();
        assert_eq!(warned, 1, "{input} to out.ivf: {warnings:?}");
    }
}
