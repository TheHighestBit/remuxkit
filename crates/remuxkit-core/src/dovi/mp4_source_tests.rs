use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use hevc_parser::hevc::{NAL_AUD, NAL_PPS, NAL_SPS, NAL_UNSPEC63, NAL_VPS};
use muxkit::{BlockAdditionMapping, FrameBuf, MappingEdits};

use super::mp4_source::{BlocksBeforeZero, Mp4Movie};
use super::obu_tests::{av1c, sequence_header};
use super::record::DVVC;
use super::rewrite::tests::{blocks, entry};
use super::rewrite_av1_tests::{assert_each_frame_converted, av1_film, to_81_with_offsets};
use super::{
    Conversion, EL_WRAPPER, Failure, Nal, NalBuf, StreamFormat, convert, nal_type, rpu_info,
};
use crate::spec::{DolbyVision, DvTarget};
use crate::testing::av1::av1_units;
use crate::testing::{
    Mp4Edit, Mp4File, Mp4Sample, Mp4Track, dolby_vision_box, esds, hevc_frame, hvcc, mp4_box, nals,
    reading_pass, rpu_nal, sound_entry, visual_entry,
};

const VPS: Nal = &[0x40, 0x01, 0x0C];
const SPS: Nal = &[0x42, 0x01, 0x01];
const PPS: Nal = &[0x44, 0x01, 0xC0];
const EL_VPS: Nal = &[0x40, 0x01, 0x0C, 0xE1];
const EL_SPS: Nal = &[0x42, 0x01, 0x01, 0xE2];
const EL_PPS: Nal = &[0x44, 0x01, 0xC1, 0xE3];

/// The `mdhd` timescale of the built video tracks
const TIMESCALE: u32 = 24_000;

/// A frame of 23.976 fps in `TIMESCALE` ticks
const FRAME_TICKS: u32 = 1001;

/// The edit's media time of `hevc_mp4`: its first frame's presentation time,
/// as the web releases have it
const MEDIA_TIME: i64 = 2002;

/// `TIMESCALE` ticks in nanoseconds, rounded toward 0 as the reader turns
/// them
fn nanos(ticks: i64) -> i64 {
    ticks * 1_000_000_000 / i64::from(TIMESCALE)
}

/// A unit of header `kind` of the base layer, then a byte
fn unit_of(kind: u8) -> NalBuf {
    vec![kind << 1, 0x01, 0xAA]
}

/// `nal` wrapped in a type 63 unit of the enhancement layer
fn wrap(nal: Nal) -> NalBuf {
    [&EL_WRAPPER[..], nal].concat()
}

/// A profile 7 access unit: a delimiter and a slice of type `slice` in the
/// base layer, then the enhancement layer's delimiter and slice, then the
/// RPU `rpu`
fn access_unit(slice: u8, rpu: &NalBuf) -> Vec<NalBuf> {
    vec![
        unit_of(NAL_AUD),
        unit_of(slice),
        wrap(&unit_of(NAL_AUD)),
        wrap(&unit_of(slice)),
        rpu.clone(),
    ]
}

/// The access units of `hevc_mp4` in decode order, each with its
/// composition offset in ticks: an IDR, a P picture two frames on, the B
/// picture between them, then a CRA
fn access_units() -> Vec<(Vec<NalBuf>, i32)> {
    let rpu = rpu_nal("transformers");
    let ticks = |frames: i32| frames * FRAME_TICKS as i32;
    vec![
        (access_unit(19, &rpu), ticks(2)),
        (access_unit(1, &rpu), ticks(3)),
        (access_unit(0, &rpu), ticks(0)),
        (access_unit(21, &rpu), ticks(2)),
    ]
}

/// An MP4 file of a profile 7 HEVC track whose EL's parameter sets are in
/// its `hvcE`, and an AAC track, written into `dir`. Its `hvcC` holds the
/// base layer's sets. One media edit starts the track at its first frame
fn hevc_mp4(dir: &Path) -> PathBuf {
    hevc_mp4_edited(dir, vec![Mp4Edit::new(167, MEDIA_TIME)])
}

/// `hevc_mp4` with the edit list `edits`
fn hevc_mp4_edited(dir: &Path, edits: Vec<Mp4Edit>) -> PathBuf {
    let samples: Vec<Mp4Sample> = (access_units().into_iter())
        .map(|(nals, offset)| {
            let units: Vec<Nal> = nals.iter().map(Vec::as_slice).collect();
            Mp4Sample {
                composition_offset: offset,
                sync: crate::dovi::is_irap(&units),
                ..Mp4Sample::new(&hevc_frame(&units), FRAME_TICKS)
            }
        })
        .collect();
    let boxes = [
        mp4_box(b"hvcC", &hvcc(&[VPS, SPS, PPS])),
        dolby_vision_box(b"dvcC", 7, 6, true, 6),
        mp4_box(b"hvcE", &hvcc(&[EL_VPS, EL_SPS, EL_PPS])),
    ];
    let entry = visual_entry(b"hev1", 64, 32, &boxes);
    let mut track = Mp4Track::new(1, b"vide", entry, TIMESCALE, samples);
    track.edits = Some(edits);
    let aac = sound_entry(
        b"mp4a",
        0,
        48_000,
        2,
        16,
        &[esds(0x40, Some(&[0x11, 0x90]))],
    );
    let audio = Mp4Track::new(
        2,
        b"soun",
        aac,
        48_000,
        vec![Mp4Sample::new(&[1, 2, 3], 1024)],
    );

    let path = dir.join("in.mp4");
    std::fs::write(&path, Mp4File::new(vec![track, audio]).bytes()).unwrap();

    path
}

/// The times the reader gives `hevc_mp4`'s blocks in decode order, before
/// the move: each frame's presentation time less the edit's media time
fn presented_nanos() -> Vec<i64> {
    let decoded = (0..).map(|n: i64| n * i64::from(FRAME_TICKS));
    (decoded.zip(access_units()))
        .map(|(decode, (_, offset))| nanos(decode) + nanos(offset.into()) - nanos(MEDIA_TIME))
        .collect()
}

/// Whether `nal` wraps a VPS, an SPS or a PPS of the enhancement layer
fn wraps_parameter_set(nal: Nal) -> bool {
    match nal {
        [_, _, wrapped @ ..] => {
            nal_type(nal) == Some(NAL_UNSPEC63)
                && matches!(nal_type(wrapped), Some(NAL_VPS | NAL_SPS | NAL_PPS))
        }
        _ => false,
    }
}

/// The MP4 arm of `Source` gives each block in decode order at its time
/// after the edit and the move, in nanoseconds. The EL of the first block
/// and of each IRAP gets the `hvcE`'s sets after its delimiter. The frame is
/// the sample as the file stores it
#[test]
fn an_mp4_tracks_blocks_come_at_their_moved_times_with_the_hvce_sets_in_their_el() {
    let dir = tempfile::tempdir().unwrap();
    let path = hevc_mp4(dir.path());
    let movie = Mp4Movie::open(&path).unwrap();
    let moved = 21_333_333;

    for track in [Some(1), None] {
        let mut source = (movie.hevc_source(track, moved, BlocksBeforeZero::MoveTrack)).unwrap();
        assert_eq!((source.track_number(), source.timestamp_scale()), (1, 1));
        let (mut times, mut sets_at) = (Vec::new(), Vec::new());
        let mut frames = Vec::new();
        while let Some(block) = source.next().unwrap() {
            times.push(block.timestamp as i64);
            if block.nals.iter().any(|nal| wraps_parameter_set(nal)) {
                // right after the EL's delimiter
                let at = block.nals.iter().position(|nal| wraps_parameter_set(nal));
                sets_at.push(at);
            }
            frames.push(block.frame.to_vec());
        }

        let expected: Vec<i64> = presented_nanos().iter().map(|t| t + moved).collect();
        assert_eq!(times, expected, "{track:?}");
        assert_eq!(
            sets_at,
            [Some(3), Some(3)],
            "{track:?}: the IDR and the CRA"
        );
        let samples: Vec<FrameBuf> = (access_units().into_iter())
            .map(|(nals, _)| hevc_frame(&nals.iter().map(Vec::as_slice).collect::<Vec<_>>()))
            .collect();
        assert_eq!(frames, samples, "{track:?}");
        assert_eq!(source.bytes_read(), source.len(), "{track:?}");
    }
}

/// A move that leaves the earliest frame before 0 is made longer, to put
/// that frame at 0, when the caller asks. Otherwise the read fails at a
/// block before 0
#[test]
fn a_move_before_0_lengthens_to_0_or_fails_by_the_callers_choice() {
    let dir = tempfile::tempdir().unwrap();
    let movie = Mp4Movie::open(&hevc_mp4(dir.path())).unwrap();
    let early = -5_000_000_000;

    let mut source = (movie.hevc_source(Some(1), early, BlocksBeforeZero::MoveTrack)).unwrap();
    let mut earliest = u64::MAX;
    while let Some(block) = source.next().unwrap() {
        earliest = earliest.min(block.timestamp);
    }
    assert_eq!(earliest, 0);

    let mut source = (movie.hevc_source(Some(1), early, BlocksBeforeZero::Fail)).unwrap();
    assert!(matches!(source.next(), Err(Failure::Stream(_))));
}

/// The pass over an MP4 track writes the bare stream with the record's
/// parameter sets behind the first delimiter, as for Matroska. The times
/// file holds the blocks' moved times in the order they are shown
#[test]
fn a_pass_over_an_mp4_track_writes_its_stream_and_the_times_mkvmerge_gives_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = hevc_mp4(dir.path());
    let (output, times) = (dir.path().join("out.hevc"), dir.path().join("times.txt"));
    let moved = 41_708_333;
    let conversion = Conversion {
        moved_nanos: moved,
        output: Some(output.clone()),
        output_format: StreamFormat::Raw,
        timestamps: Some(times.clone()),
        dolby_vision: Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        }),
        ..reading_pass(path, StreamFormat::Mp4, Some(1))
    };

    let (summary, _) = convert(&conversion, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!(summary.rpus, 4);
    let out = std::fs::read(&output).unwrap();
    let kinds: Vec<u8> = nals(&out).iter().map(|nal| nal[0] >> 1).collect();
    assert_eq!(
        kinds,
        [
            35, 32, 33, 34, 19, 62, 35, 1, 62, 35, 0, 62, 35, 32, 33, 34, 21, 62
        ],
        "the sets follow each IRAP's delimiter, the layer is gone"
    );
    assert_eq!(rpu_info(nals(&out)[5]).unwrap().profile, 8);

    let mut shown: Vec<i64> = presented_nanos().iter().map(|t| t + moved).collect();
    shown.sort_unstable();
    let written = std::fs::read_to_string(&times).unwrap();
    let millis: Vec<f64> = (written.lines().skip(1))
        .map(|l| l.parse().unwrap())
        .collect();
    let expected: Vec<f64> = shown.iter().map(|&t| t as f64 / 1e6).collect();
    assert_eq!(millis.len(), expected.len());
    for (written, expected) in millis.iter().zip(&expected) {
        assert!(
            (written - expected).abs() < 0.5,
            "{written} against {expected}"
        );
    }
}

/// An MP4 file of `av1_film`'s AV1 track, written into `dir`. Its `av1C`
/// holds the first unit's metadata, and its record is of profile 10. The
/// frames lie at 1000, 1042 and 1083 ms. The first sample alone is a sync
/// sample
fn av1_mp4(dir: &Path) -> PathBuf {
    let (config, units) = av1_film();
    let ticks = [42, 41, 41];
    let samples: Vec<Mp4Sample> = (units.iter().zip(ticks).enumerate())
        .map(|(n, (unit, duration))| Mp4Sample {
            sync: n == 0,
            ..Mp4Sample::new(unit, duration)
        })
        .collect();
    let boxes = [
        mp4_box(b"av1C", &config),
        dolby_vision_box(b"dvvC", 10, 1, false, 1),
    ];
    let entry = visual_entry(b"av01", 64, 32, &boxes);
    let mut track = Mp4Track::new(1, b"vide", entry, 1000, samples);
    track.edits = Some(vec![Mp4Edit::new(0, -1), Mp4Edit::new(125, 0)]);
    track.edits.as_mut().unwrap()[0].segment_duration = 1000;

    let path = dir.join("av1.mp4");
    std::fs::write(&path, Mp4File::new(vec![track]).bytes()).unwrap();

    path
}

/// The converted AV1 track of an MP4 file goes into a Matroska file of its
/// own, under the entry the reader makes of the track. The entry takes the
/// mapping edits and loses the first unit's metadata from its `av1C`. Each
/// block keeps its time and its sync flag. The track's own extraction is
/// written out of it as IVF
#[test]
fn a_converted_av1_track_of_an_mp4_goes_into_a_matroska_file_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let input = av1_mp4(dir.path());
    let (output, ivf) = (dir.path().join("out.mkv"), dir.path().join("out.ivf"));
    let record = BlockAdditionMapping {
        id_value: None,
        name: Some("Dolby Vision configuration".to_owned()),
        id_type: DVVC,
        extra_data: [&[1, 0, 0x14, 0x0D, 0x10][..], &[0; 19]].concat(),
    };
    let conversion = Conversion {
        moved_nanos: 21_000_000,
        output: Some(output.clone()),
        output_format: StreamFormat::Matroska,
        extraction: Some(ivf.clone()),
        mappings: MappingEdits {
            remove: vec![DVVC],
            add: vec![record.clone()],
            max_block_addition_id: Some(1),
        },
        frame_rate: Some((24_000, 1001)),
        picture: Some((64, 32)),
        dolby_vision: Some(to_81_with_offsets()),
        ..reading_pass(input, StreamFormat::Mp4, Some(1))
    };

    let (summary, warnings) = convert(&conversion, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!((summary.rpus, warnings), (3, Vec::new()));
    let (codec_private, mappings) = entry(&output, 1);
    assert_eq!(codec_private, av1c(0, &[sequence_header()]));
    let name = record.name.clone().unwrap().into_bytes();
    assert_eq!(mappings, [(name, record.id_type, record.extra_data)]);
    let times: Vec<u64> = blocks(&output).map(|(_, time, _)| time).collect();
    // after the empty edit of 1 s, and the move
    assert_eq!(times, [1_021_000_000, 1_063_000_000, 1_104_000_000]);
    assert_each_frame_converted(&av1_units(&output));
    assert_each_frame_converted(&av1_units(&ivf));

    let keyframes: Vec<bool> = {
        let input = std::io::BufReader::new(std::fs::File::open(&output).unwrap());
        let mut demuxer = matroska_demuxer::MatroskaFile::open(input).unwrap();
        let mut frame = matroska_demuxer::Frame::default();
        let mut flags = Vec::new();
        while demuxer.next_frame(&mut frame).unwrap() {
            flags.push(frame.is_keyframe == Some(true));
        }
        flags
    };
    assert_eq!(keyframes, [true, false, false]);
}

/// The MP4 arm reads a video track of a codec the pass reads, which the
/// reader times
#[test]
fn the_mp4_arm_refuses_a_track_it_does_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let movie = Mp4Movie::open(&hevc_mp4(dir.path())).unwrap();
    let refused = |result: Result<(), Failure>| match result {
        Err(Failure::Stream(reason)) => reason,
        other => panic!("not refused: {other:?}"),
    };
    let lifted = BlocksBeforeZero::MoveTrack;
    let hevc = |track| movie.hevc_source(Some(track), 0, lifted).map(|_| ());
    assert_eq!(refused(hevc(5)), "the file has no track 5");
    assert_eq!(refused(hevc(2)), "track 2 is not HEVC");
    let av1 = movie.av1_source(None, 0, lifted).map(|_| ());
    assert_eq!(refused(av1), "the file has no AV1 video track");

    // two media edits leave the track untimed
    let edits = vec![Mp4Edit::new(80, 0), Mp4Edit::new(80, MEDIA_TIME)];
    let movie = Mp4Movie::open(&hevc_mp4_edited(dir.path(), edits)).unwrap();
    let reason = refused(movie.hevc_source(Some(1), 0, lifted).map(|_| ()));
    assert!(reason.starts_with("track 1 cannot be read: "), "{reason}");
}
