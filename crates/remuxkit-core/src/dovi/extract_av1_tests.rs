use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::convert::Summary;
use super::convert_av1_tests::{AUD, IDR, TRAIL};
use super::extract::Repeated;
use super::obu::{Av1c, DynamicMetadata, obus};
use super::obu_tests::{
    av1c, delimiter, hidden, reduced_sequence_header, sequence_header, show_existing, shown, unit,
};
use super::{Conversion, Failure, Nal, StreamBuf, StreamFormat, TemporalUnitBuf, convert};
use crate::testing::av1::{
    DYNAMIC_HDR_AV1_FRAMES, DynamicHdrAv1Source, IVF_HEADER, hdr10plus_obu, matroska_av1,
    matroska_av1_codec_private, obu_of_rpu_nal, write_ivf,
};
use crate::testing::{
    self, Unit, dev_tool, hdr10plus_json_averages, hdr10plus_sei, matroska_hevc_timed,
    reading_pass, rpu_file_of, rpu_nal, run_mkvmerge,
};

/// The RPU file and the HDR10+ JSON an extraction writes into `dir`
struct Extracted {
    rpus: PathBuf,
    json: PathBuf,
}

impl Extracted {
    fn in_dir(dir: &Path) -> Extracted {
        Extracted {
            rpus: dir.join("out.bin"),
            json: dir.join("out.json"),
        }
    }

    /// The bytes of both files
    fn bytes(&self) -> (StreamBuf, Vec<u8>) {
        let read = |path: &Path| std::fs::read(path).unwrap();

        (read(&self.rpus), read(&self.json))
    }
}

/// The extraction of the RPUs and the HDR10+ metadata of track `track` of
/// `input`, stored as `format`, into `extracted`. It writes no stream.
/// Returns what the pass counted
fn extract(
    input: &Path,
    format: StreamFormat,
    track: Option<u64>,
    extracted: &Extracted,
) -> Result<Summary, Failure> {
    let conversion = Conversion {
        rpu_out: Some(extracted.rpus.clone()),
        hdr10plus_out: Some(extracted.json.clone()),
        ..reading_pass(input.to_owned(), format, track)
    };

    convert(&conversion, &mut |_| {}, &AtomicBool::new(false)).map(|(summary, _)| summary)
}

/// The same RPUs and HDR10+ metadata give the same files out of an HEVC
/// track in Matroska, and out of an AV1 track in Matroska and in IVF,
/// through the whole pass of an extraction. No outside tool reads AV1 RPUs,
/// so the HEVC pass is the reference. The AV1 units hide a frame and show
/// it later. The av1C holds the first unit's metadata OBUs, as mkvmerge
/// writes it from an IVF file
#[test]
fn an_av1_track_extracts_the_files_its_hevc_twin_extracts() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let extracted = Extracted::in_dir(dir.path());
    let rpus = [
        rpu_nal("transformers"),
        rpu_nal("pianist"),
        rpu_nal("green-mile"),
    ];
    let averages = [100, 200, 300];

    let seis = averages.map(hdr10plus_sei);
    let slices = [IDR, TRAIL, TRAIL];
    let hevc_units: Vec<[Nal; 4]> = (0..3)
        .map(|n| [AUD, &seis[n][..], slices[n], &rpus[n][..]])
        .collect();
    let blocks: Vec<(i16, Unit)> = (0..3)
        .map(|n| (40 * n as i16, &hevc_units[n][..]))
        .collect();
    std::fs::write(path("hevc.mkv"), matroska_hevc_timed(&[], &blocks)).unwrap();

    let (hdr10plus, rpu) = (
        |n: usize| hdr10plus_obu(averages[n]),
        |n: usize| obu_of_rpu_nal(&rpus[n]),
    );
    let units = [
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
    std::fs::write(path("av1.mkv"), matroska_av1(&config, &units)).unwrap();
    write_ivf(&path("av1.ivf"), IVF_HEADER, &units);

    extract(&path("hevc.mkv"), StreamFormat::Matroska, None, &extracted).unwrap();
    let hevc = extracted.bytes();
    assert_eq!(hevc.0, rpu_file_of(&rpus));
    assert_eq!(hdr10plus_json_averages(&extracted.json), averages);

    for (input, format, track) in [
        ("av1.mkv", StreamFormat::Matroska, Some(1)),
        // the first video track of a codec the pass reads, AV1 here
        ("av1.mkv", StreamFormat::Matroska, None),
        ("av1.ivf", StreamFormat::Ivf, None),
    ] {
        let summary = extract(&path(input), format, track, &extracted).unwrap();
        assert!(extracted.bytes() == hevc, "{input} {track:?}");
        assert_eq!((summary.rpus, summary.duplicates), (3, 0));
        assert_eq!(summary.repeated, Repeated::default());
    }
}

/// An AV1 frame without an RPU or HDR10+ metadata of its own repeats the
/// frame's before it in the files, as an HEVC frame does. The summary names
/// the frames that repeat
#[test]
fn an_av1_frame_without_metadata_repeats_the_frame_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let ivf = dir.path().join("in.ivf");
    let extracted = Extracted::in_dir(dir.path());
    let (first, second) = (rpu_nal("pianist"), rpu_nal("green-mile"));
    let units = [
        unit(&[
            delimiter(),
            sequence_header(),
            hdr10plus_obu(100),
            obu_of_rpu_nal(&first),
            shown(),
        ]),
        unit(&[delimiter(), shown()]),
        unit(&[delimiter(), obu_of_rpu_nal(&second), shown()]),
        unit(&[delimiter(), hdr10plus_obu(400), shown()]),
    ];
    write_ivf(&ivf, IVF_HEADER, &units);

    let summary = extract(&ivf, StreamFormat::Ivf, None, &extracted).unwrap();
    let repeated_rpus = [&first, &first, &second, &second].map(|rpu| rpu.to_vec());
    assert_eq!(extracted.bytes().0, rpu_file_of(&repeated_rpus));
    assert_eq!(
        hdr10plus_json_averages(&extracted.json),
        [100, 100, 100, 400]
    );
    assert_eq!(
        summary.repeated,
        Repeated {
            rpus: vec![1, 3],
            hdr10plus: vec![1, 2],
        }
    );
}

/// The pass over an AV1 track of Matroska starts from the sequence header
/// among the track's config OBUs, past the metadata OBUs beside it. Every
/// frame of a stream with a reduced still picture header is shown, though
/// the frame's header does not say so
#[test]
fn the_pass_over_an_av1_track_starts_from_the_sequence_header_of_its_av1c() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    let extracted = Extracted::in_dir(dir.path());
    let rpu = obu_of_rpu_nal(&rpu_nal("pianist"));
    let units: Vec<TemporalUnitBuf> = (100..102)
        .map(|average| unit(&[delimiter(), hdr10plus_obu(average), rpu.clone(), hidden()]))
        .collect();
    let still = av1c(0, &[reduced_sequence_header(), hdr10plus_obu(100), rpu]);
    std::fs::write(&input, matroska_av1(&still, &units)).unwrap();

    let summary = extract(&input, StreamFormat::Matroska, Some(1), &extracted).unwrap();
    assert_eq!(summary.rpus, 2);
    assert_eq!(hdr10plus_json_averages(&extracted.json), [100, 101]);

    // the default sequence header hides those frames
    std::fs::write(&input, matroska_av1(&av1c(0, &[sequence_header()]), &units)).unwrap();
    let failed = extract(&input, StreamFormat::Matroska, Some(1), &extracted);
    assert!(matches!(failed, Err(Failure::Stream(_))), "got: {failed:?}");
}

/// Runs with mkvmerge in tools/. mkvmerge muxes the IVF file of the
/// libsvtav1 source, and copies the first unit's RPU and HDR10+ into the
/// av1C. Each frame's own metadata comes out in display order, from that
/// file as from the source's own Matroska and IVF files
#[test]
fn a_matroska_file_mkvmerge_muxed_from_ivf_gives_each_frames_own_metadata() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let muxed = dir.path().join("muxed.mkv");
    let text = |path: &Path| path.to_string_lossy().into_owned();
    run_mkvmerge(&mkvmerge, &["-q", "-o", &text(&muxed), &text(&source.ivf)]);
    let av1c = matroska_av1_codec_private(&muxed);
    let config_obus = obus(Av1c::read(&av1c).unwrap().config_obus).unwrap();
    let held: Vec<DynamicMetadata> = (config_obus.iter())
        .filter_map(|obu| obu.dynamic_metadata().unwrap())
        .collect();
    assert!(
        matches!(
            held[..],
            [DynamicMetadata::Hdr10Plus(_), DynamicMetadata::Rpu(_)]
        ),
        "mkvmerge's av1C holds the first unit's HDR10+ and RPU: {held:?}"
    );

    let extracted = Extracted::in_dir(dir.path());
    let averages = (0..DYNAMIC_HDR_AV1_FRAMES).map(DynamicHdrAv1Source::hdr10plus_average);
    for (input, format) in [
        (&muxed, StreamFormat::Matroska),
        (&source.matroska, StreamFormat::Matroska),
        (&source.ivf, StreamFormat::Ivf),
    ] {
        let summary = extract(input, format, None, &extracted).unwrap();
        assert!(
            extracted.bytes().0 == rpu_file_of(&source.rpus),
            "the RPUs of {}",
            input.display()
        );
        let json = hdr10plus_json_averages(&extracted.json);
        assert!(json.into_iter().eq(averages.clone()), "{}", input.display());
        assert_eq!(summary.repeated, Repeated::default(), "{}", input.display());
    }
}
