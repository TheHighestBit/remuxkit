use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use matroska_demuxer::MatroskaFile;
use muxkit::{BlockAdditionMapping, MappingEdits, check};

use super::carry::carry_tests::times_in;
use super::convert::Summary;
use super::ivf::{IvfHeader, ivf_frame_times};
use super::obu_tests::{av1c, delimiter, sequence_header, shown, timed_sequence_header, unit};
use super::record::DVVC;
use super::rewrite::tests::{blocks, entry};
use super::rewrite_av1_tests::{assert_each_frame_converted, av1_film, to_81_with_offsets};
use super::{
    Conversion, Failure, MuxedIvf, StreamFormat, TemporalUnit, convert, convert_with_warnings,
    decoder_model_warning,
};
use crate::spec::Hdr10Plus;
use crate::testing::av1::{
    IVF_HEADER, av1_units, matroska_av1_codec_private, matroska_av1_timed, write_ivf_at,
};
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

/// What the pass of `conversion` counted, and the warnings of its copy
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

/// A Matroska copy for mkvmerge holds the AV1 track alone, converted. It
/// keeps the track's number and UID, read from the file when the plan names
/// no track, and each block's time. Its entry takes the record and its av1C
/// loses the first unit's metadata
#[test]
fn a_pass_copies_an_av1_track_alone_into_matroska_for_mkvmerge() {
    let dir = tempfile::tempdir().unwrap();
    let input = film_in_matroska(dir.path());
    let output = dir.path().join("out.mkv");
    let record = BlockAdditionMapping {
        id_value: None,
        name: Some("Dolby Vision configuration".to_owned()),
        id_type: DVVC,
        extra_data: [&[1, 0, 0x14, 0x0D, 0x10][..], &[0; 19]].concat(),
    };
    let mappings = MappingEdits {
        remove: vec![DVVC],
        add: vec![record.clone()],
        max_block_addition_id: Some(1),
    };

    for track in [Some(1), None] {
        let pass = to_81(&input, StreamFormat::Matroska, track);
        let conversion = Conversion {
            mappings: mappings.clone(),
            ..writing(pass, &output, StreamFormat::Matroska)
        };
        let (summary, warnings) = converted(&conversion);
        assert_eq!((summary.rpus, warnings), (3, Vec::new()), "{track:?}");
        check(&output).unwrap();

        let copy = MatroskaFile::open(File::open(&output).unwrap()).unwrap();
        let tracks: Vec<(u64, u64)> = (copy.tracks().iter())
            .map(|t| (t.track_number().get(), t.track_uid().get()))
            .collect();
        assert_eq!(tracks, [(1, 101)], "{track:?}: the track alone");
        let (codec_private, written_mappings) = entry(&output, 1);
        assert_eq!(codec_private, av1c(0, &[sequence_header()]), "{track:?}");
        let name = record.name.clone().unwrap().into_bytes();
        let written = (name, record.id_type, record.extra_data.clone());
        assert_eq!(written_mappings, [written], "{track:?}");
        let times: Vec<u64> = blocks(&output).map(|(_, time, _)| time).collect();
        assert_eq!(times, FILM_MILLIS.map(|millis| millis as u64), "{track:?}");
        assert_each_frame_converted(&av1_units(&output));
    }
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

/// The track's own extraction beside its Matroska copy is written out of the
/// copy. It is the IVF the pass writes of the track extracted alone: each
/// block's time in the steps of a rate the times lie on
#[test]
fn a_kept_track_extracted_out_of_its_copy_is_the_ivf_of_the_track_extracted_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let input = film_in_matroska(dir.path());
    let pass = Conversion {
        frame_rate: FIELD_RATE,
        ..to_81(&input, StreamFormat::Matroska, Some(1))
    };
    let kept = Conversion {
        extraction: Some(path("kept.ivf")),
        ..writing(pass.clone(), &path("out.mkv"), StreamFormat::Matroska)
    };
    converted(&kept);
    converted(&writing(pass, &path("alone.ivf"), StreamFormat::Ivf));

    let read = |name: &str| std::fs::read(path(name)).unwrap();
    assert_eq!(read("kept.ivf"), read("alone.ivf"));
    let written = ivf_frame_times(&path("kept.ivf")).unwrap();
    assert_eq!(written, (IVF_HEADER, vec![24, 25, 26]));
}

/// mkvmerge numbers the frames of an IVF file at one rate. The copy of its
/// mux gets the IVF file's frame times in a timestamps file for the remux,
/// on the grid of the track's frame rate, with a frame left out kept. The
/// track's own extraction keeps the IVF file's header and times, as the
/// IVF file converted alone does
#[test]
fn a_track_muxed_from_ivf_keeps_the_times_and_the_header_of_its_ivf_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    // the IVF file counts milliseconds, with 22 frames left out after the
    // second
    let (ivf, millis) = (path("in.ivf"), [0, 42, 1001]);
    let header = IvfHeader {
        rate: 1000,
        scale: 1,
        ..IVF_HEADER
    };
    let (_, units) = av1_film();
    write_ivf_at(&ivf, header, &units, &millis);
    let muxed = film_in_matroska(dir.path());
    let conversion = Conversion {
        frame_rate: Some((24000, 1001)),
        muxed_ivf: Some(MuxedIvf {
            ivf,
            timestamps: path("times.txt"),
        }),
        extraction: Some(path("kept.ivf")),
        ..writing(
            to_81(&muxed, StreamFormat::Matroska, Some(1)),
            &path("out.mkv"),
            StreamFormat::Matroska,
        )
    };
    converted(&conversion);

    let times: Vec<f64> = (times_in(&path("times.txt")).iter())
        .map(|line| line.parse().unwrap())
        .collect();
    let rounded: Vec<u64> = times.iter().map(|time| time.round() as u64).collect();
    assert_eq!(rounded, millis);
    let frame_millis = times[1] - times[0];
    assert!(
        (frame_millis - 1001.0 / 24.0).abs() < 1e-3,
        "a frame of 23.976 fps: {times:?}"
    );

    assert_eq!(
        ivf_frame_times(&path("kept.ivf")).unwrap(),
        (header, millis.to_vec())
    );
    assert_each_frame_converted(&av1_units(&path("kept.ivf")));
}

/// mkvmerge drops a frame of 0 bytes of an IVF file, and zero padding after
/// its last frame. Neither gets a time in the timestamps file of its mux.
/// A copy of another number of frames than the IVF file holds fails, as
/// mkvmerge's mux of a file whose frames start without a temporal delimiter
/// holds one frame
#[test]
fn the_copy_of_a_track_muxed_from_ivf_holds_as_many_frames_as_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let (_, units) = av1_film();
    let muxed = film_in_matroska(dir.path());
    let header = IvfHeader {
        rate: 1000,
        scale: 1,
        ..IVF_HEADER
    };
    let conversion = |ivf: PathBuf| Conversion {
        frame_rate: Some((24000, 1001)),
        muxed_ivf: Some(MuxedIvf {
            ivf,
            timestamps: path("times.txt"),
        }),
        ..writing(
            to_81(&muxed, StreamFormat::Matroska, Some(1)),
            &path("out.mkv"),
            StreamFormat::Matroska,
        )
    };

    // a frame of 0 bytes before the last frame, and padding of ten frame
    // headers after it
    let padded = path("padded.ivf");
    write_ivf_at(&padded, header, &units, &[0, 42, 83]);
    let mut file = std::fs::read(&padded).unwrap();
    // past the last frame's header of 12 bytes and its unit
    let last_frame = file.len() - (12 + units[2].len());
    let empty_frame = [&[0; 4][..], &63u64.to_le_bytes()].concat();
    file.splice(last_frame..last_frame, empty_frame);
    file.extend([0; 120]);
    std::fs::write(&padded, file).unwrap();
    converted(&conversion(padded));
    let rounded: Vec<u64> = (times_in(&path("times.txt")).iter())
        .map(|line| line.parse::<f64>().unwrap().round() as u64)
        .collect();
    assert_eq!(rounded, [0, 42, 83]);

    let more = path("more.ivf");
    let four_units = [&units[..], &units[2..]].concat();
    write_ivf_at(&more, header, &four_units, &[0, 42, 83, 125]);
    let cancel = AtomicBool::new(false);
    let failed = convert(&conversion(more), &mut |_| {}, &cancel);
    assert!(matches!(failed, Err(Failure::Stream(_))), "{failed:?}");
}

/// A pass that makes the units of a stream signalling a decoder model longer
/// warns once for the track, whether it writes a Matroska copy, the copy and
/// the track's IVF, or IVF alone, from Matroska or from IVF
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
    for (input, format, output, written, extraction) in [
        ("in.mkv", matroska, "out.mkv", matroska, None),
        ("in.mkv", matroska, "kept.mkv", matroska, Some("kept.ivf")),
        ("in.mkv", matroska, "out.ivf", ivf, None),
        ("in.ivf", ivf, "out.ivf", ivf, None),
    ] {
        let injecting = Conversion {
            hdr10plus: Some(Hdr10Plus::File(json.clone())),
            hdr10plus_in: Some(json.clone()),
            frame_rate: Some((1000, 1)),
            picture: Some(probed_picture()),
            extraction: extraction.map(path),
            ..reading_pass(path(input), format, None)
        };
        let conversion = writing(injecting, &path(output), written);
        let cancel = AtomicBool::new(false);
        let warnings = convert_with_warnings(&conversion, &mut |_| {}, &cancel).unwrap();
        let warned = warnings.iter().filter(|w| **w == warning).count();
        assert_eq!(warned, 1, "{input} to {output}: {warnings:?}");
    }

    // the copy's av1C holds no RPU or HDR10+, so its edit takes nothing out
    let modelled_av1c = av1c(0, &[timed_sequence_header(Some(0), true)]);
    assert_eq!(matroska_av1_codec_private(&path("out.mkv")), modelled_av1c);
}
