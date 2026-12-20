//! What the stage reads of a converted track's entry and blocks, and what
//! it writes of them. The expected entries and blocks are the source's,
//! with the edits of the conversion worked out by hand

use std::fs::File;

use muxkit::{MappingEdits, MatroskaFile, id};

use super::conversion_tests::{
    AUD, IDR, PPS, SPS, T35, TRAIL, VPS, converted_at, entry_of, film_with_additions,
    mapping_types, removing_dolby_vision, run_converting, writing_rpus, written,
};
use super::tests::{job, kept};
use super::{Mux, MuxError};
use crate::dovi::{Conversion, StreamFormat, TemporalUnitBuf, av1c, shown, unit};
use crate::spec::Hdr10Plus;
use crate::testing::av1::{IVF_HEADER, hdr10plus_obu, rpu_obu};
use crate::testing::{
    Element, block, cluster, hevc_frame, hvcc, matroska, reading_pass, rpu_file_of, rpu_nal,
    simple_block, track_entry,
};

/// A Matroska file of one AV1 track whose CodecID is `codec_id`, whose
/// CodecPrivate is `av1c`, and whose blocks are `units`, a millisecond
/// apart
fn av1_film(codec_id: &[u8], av1c: &[u8], units: &[TemporalUnitBuf]) -> Vec<u8> {
    let picture = vec![
        Element::uint(id::PIXEL_WIDTH, IVF_HEADER.width.into()),
        Element::uint(id::PIXEL_HEIGHT, IVF_HEADER.height.into()),
    ];
    let fields = vec![
        Element::uint(id::TRACK_TYPE, 1),
        Element::Data(id::CODEC_ID, codec_id.to_vec()),
        Element::Data(id::CODEC_PRIVATE, av1c.to_vec()),
        Element::Master(id::VIDEO, picture),
    ];
    let blocks = (units.iter().enumerate())
        .map(|(n, unit)| simple_block(1, n as i16, unit))
        .collect();
    let info = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];

    matroska(vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, vec![track_entry(1, 101, fields)]),
        cluster(0, blocks),
    ])
}

/// The job that keeps the one track of `film`, written into `dir`
fn keeping_its_track(dir: &std::path::Path, film: &[u8]) -> Mux {
    let mut job = job(dir, film);
    job.tracks = vec![kept(1, 101)];

    job
}

/// A conversion of an AV1 track that changes neither its RPUs nor its
/// HDR10+ leaves its av1C as the source has it. The pass here only writes
/// the frames' RPUs into a file. The frames keep their RPUs, and the av1C
/// keeps its own
#[test]
fn an_av1_tracks_av1c_stays_where_the_conversion_changes_no_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let source_av1c = av1c(0, &[rpu_obu("pianist")]);
    let units: Vec<TemporalUnitBuf> = (0..2)
        .map(|_| unit(&[rpu_obu("pianist"), shown()]))
        .collect();
    let job = keeping_its_track(dir.path(), &av1_film(b"V_AV1", &source_av1c, &units));
    let extracting = Conversion {
        rpu_out: Some(dir.path().join("out.bin")),
        ..reading_pass(job.input().to_owned(), StreamFormat::Matroska, Some(1))
    };
    run_converting(&job, &converted_at(0, extracting)).unwrap();

    let written_entry = entry_of(&job.output, 1);
    assert_eq!(written_entry.codec_private(), Some(&source_av1c[..]));
    let frames: Vec<Vec<u8>> = (written(&job.output).into_iter())
        .map(|packet| packet.frame)
        .collect();
    assert_eq!(frames, units);
}

/// A CodecID of V_AV1 padded with NUL bytes is AV1's. A string may end in
/// NUL octets (RFC 8794, 13). Its track converts as AV1. A drop of HDR10+
/// takes the HDR10+ metadata OBU out of each frame, and the RPU out of the
/// av1C
#[test]
fn a_codec_id_padded_with_nuls_names_its_codec() {
    let dir = tempfile::tempdir().unwrap();
    let units: Vec<TemporalUnitBuf> = [100, 200]
        .map(|average| unit(&[hdr10plus_obu(average), shown()]))
        .to_vec();
    let film = av1_film(b"V_AV1\0\0", &av1c(0, &[rpu_obu("pianist")]), &units);
    let job = keeping_its_track(dir.path(), &film);
    let dropping = Conversion {
        hdr10plus: Some(Hdr10Plus::Drop),
        mappings: MappingEdits {
            remove: vec![T35],
            ..MappingEdits::default()
        },
        ..reading_pass(job.input().to_owned(), StreamFormat::Matroska, Some(1))
    };
    run_converting(&job, &converted_at(0, dropping)).unwrap();

    let frames: Vec<Vec<u8>> = (written(&job.output).into_iter())
        .map(|packet| packet.frame)
        .collect();
    assert_eq!(frames, [unit(&[shown()]), unit(&[shown()])]);
    let written_entry = entry_of(&job.output, 1);
    assert_eq!(written_entry.codec_private(), Some(&av1c(0, &[])[..]));
}

/// The BlockAddID and the BlockAdditional of each BlockMore of the file at
/// `path`, in the file's order
fn additions_written(path: &std::path::Path) -> Vec<(u64, Vec<u8>)> {
    let mut file = MatroskaFile::open(File::open(path).unwrap()).unwrap();
    let mut additions = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        let of_packet = packet
            .additions
            .iter()
            .map(|(id, data)| (id, data.to_vec()));
        additions.extend(of_packet);
    }

    additions
}

/// A WebM file's BlockMores of BlockAddID 4 go with a removal of ITU-T
/// T.35 metadata only where no mapping names BlockAddID 4. An entry that
/// maps BlockAddID 4 to another BlockAddIDType keeps that mapping and those
/// BlockMores
#[test]
fn a_webm_files_blockmores_of_a_mapped_block_add_id_4_stay() {
    const OPAQUE: u64 = 1;
    let dir = tempfile::tempdir().unwrap();
    let job = keeping_its_track(dir.path(), &film_with_additions("webm", Some(OPAQUE)));
    let dropping = Conversion {
        hdr10plus: Some(Hdr10Plus::Drop),
        mappings: MappingEdits {
            remove: vec![T35],
            ..MappingEdits::default()
        },
        ..reading_pass(job.input().to_owned(), StreamFormat::Matroska, Some(1))
    };
    run_converting(&job, &converted_at(0, dropping)).unwrap();

    let of_a_block = [(4, b"hdr10+".to_vec()), (2, b"two".to_vec())];
    let of_both_blocks = [of_a_block.clone(), of_a_block].concat();
    assert_eq!(additions_written(&job.output), of_both_blocks);
    assert_eq!(mapping_types(&entry_of(&job.output, 1)), [OPAQUE]);
}

/// A film of an HEVC track 1 of frames of 40 ms and an audio track 2, at
/// ticks of a millisecond. Its video is an IDR at 0 ms, a block at 40 ms
/// that laces two frames of the same length, and a frame at 120 ms. Each
/// frame holds a delimiter, a slice and the RPU of profile 7. An audio
/// block follows each video block at its time
fn film_with_a_lace() -> Vec<u8> {
    let rpu = rpu_nal("transformers");
    let video = track_entry(
        1,
        201,
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
            Element::Data(id::CODEC_PRIVATE, hvcc(&[VPS, SPS, PPS])),
            Element::uint(id::DEFAULT_DURATION, 40_000_000),
        ],
    );
    let audio = track_entry(
        2,
        202,
        vec![
            Element::uint(id::TRACK_TYPE, 2),
            Element::Data(id::CODEC_ID, b"A_AC3".to_vec()),
        ],
    );
    let frame = |slice| hevc_frame(&[AUD, slice, &rpu]);
    // a keyframe of two frames in a lace of a fixed size: the count of
    // frames less one, then the frames (RFC 9559)
    let laced = [&[1][..], &frame(TRAIL), &frame(TRAIL)].concat();
    let blocks = vec![
        simple_block(1, 0, &frame(IDR)),
        simple_block(2, 0, b"audio 0"),
        Element::Data(id::SIMPLE_BLOCK, block(1, 40, 0x80 | 0x04, &laced)),
        simple_block(2, 40, b"audio 1"),
        simple_block(1, 120, &frame(TRAIL)),
        simple_block(2, 120, b"audio 2"),
    ];
    let info = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];

    matroska(vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, vec![video, audio]),
        cluster(0, blocks),
    ])
}

/// A converted HEVC track with a laced block fails the job by name. Its
/// pass takes one frame a block. No frame of the lace is written alone,
/// whether the pass gives each frame back as it takes it or holds the
/// frames
#[test]
fn a_laced_block_of_a_converted_hevc_track_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film_with_a_lace());
    job.tracks = vec![kept(1, 201), kept(2, 202)];
    let rpus: Vec<_> = (0..4)
        .map(crate::testing::av1::rpu_of_more_than_512_bytes)
        .collect();
    let rpu_file = dir.path().join("in.bin");
    std::fs::write(&rpu_file, rpu_file_of(&rpus)).unwrap();
    let conversions = [
        removing_dolby_vision(job.input(), StreamFormat::Matroska, Some(1)),
        writing_rpus(job.input(), &rpu_file),
    ];

    for conversion in conversions {
        let holds = conversion.rpu_in.is_some();
        match run_converting(&job, &converted_at(0, conversion)) {
            Err(MuxError::Failed(reason)) => {
                let says = "track 0 has a block with several frames";
                assert!(reason.contains(says), "{reason}");
            }
            other => panic!("holding frames: {holds}: {other:?}"),
        }
        let at_the_lace = (written(&job.output).into_iter())
            .filter(|packet| packet.track == 1 && packet.time.as_millis() == 40);
        assert_eq!(at_the_lace.count(), 0, "holding frames: {holds}");
    }
}
