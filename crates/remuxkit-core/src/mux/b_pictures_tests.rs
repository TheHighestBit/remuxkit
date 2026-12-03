//! Whether a packet of a picture holds a B picture, held against headers
//! written field by field: the vop_coding_type that follows a VOP's start
//! code in MPEG-4 Part 2, and the slice_type that follows
//! first_mb_in_slice in an H.264 slice header, whose NAL units stand
//! behind the lengths an AVCDecoderConfigurationRecord sizes

use std::path::PathBuf;

use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;
use muxkit::ebml::{write_element, write_uint};
use muxkit::{TrackEntry, id};

use super::b_pictures::{PictureCoding, holds_a_b_picture};
use super::piped_picture_tests::fixture_in;
use super::piped_tests::piped_job;
use super::tests::run;
use super::{Mux, MuxError, Source};
use crate::testing::ffmpeg_to_file;

/// The start code of a VOP
const VOP_START: [u8; 4] = [0, 0, 1, 0xB6];

/// The start code of a video object layer
const VOL_START: [u8; 4] = [0, 0, 1, 0x20];

/// A VOP of `vop_coding_type`, which its two first bits after the start
/// code hold. The bits after them are the VOP's other fields, which no test
/// reads
fn vop(vop_coding_type: u8) -> Vec<u8> {
    [&VOP_START[..], &[vop_coding_type << 6 | 0x15, 0x5A, 0x5A]].concat()
}

/// The vop_coding_types of an I-VOP, a P-VOP, a B-VOP and an S-VOP
const I_VOP: u8 = 0;
const P_VOP: u8 = 1;
const B_VOP: u8 = 2;
const S_VOP: u8 = 3;

#[test]
fn a_packet_of_mpeg4_part_2_holds_a_b_picture_where_a_vop_is_a_b_vop() {
    let coding = PictureCoding::Mpeg4Part2;
    let headers = [&VOL_START[..], &[0x01, 0x09, 0x08]].concat();

    assert!(!holds_a_b_picture(coding, &[headers, vop(I_VOP)].concat()));
    for vop_coding_type in [I_VOP, P_VOP, S_VOP] {
        assert!(!holds_a_b_picture(coding, &vop(vop_coding_type)));
    }
    assert!(holds_a_b_picture(coding, &vop(B_VOP)));
    // a packed bitstream holds a P-VOP and the B-VOP shown ahead of it
    assert!(holds_a_b_picture(
        coding,
        &[vop(P_VOP), vop(B_VOP)].concat()
    ));
    // a start code that the packet's end cuts holds no VOP
    assert!(!holds_a_b_picture(coding, &VOP_START));
}

/// The nal_unit_types of a slice, of a slice of an IDR picture, of SEI and
/// of an access unit delimiter
const SLICE: u8 = 1;
const IDR_SLICE: u8 = 5;
const SEI: u8 = 6;
const ACCESS_UNIT_DELIMITER: u8 = 9;

/// A NAL unit of `nal_unit_type` with nal_ref_idc 2 whose RBSP starts with
/// the codes `first_mb_in_slice` and `slice_type`, then pic_parameter_set_id
/// 0. The bytes are as written, with no emulation prevention byte
fn slice(nal_unit_type: u8, first_mb_in_slice: u64, slice_type: u64) -> Vec<u8> {
    let mut w = BitstreamIoWriter::with_capacity(8);
    w.write_ue(first_mb_in_slice).unwrap();
    w.write_ue(slice_type).unwrap();
    w.write_ue(0).unwrap();
    w.byte_align().unwrap();

    [vec![0x40 | nal_unit_type], w.into_inner(), vec![0x88, 0x84]].concat()
}

/// `nals`, each behind its length in `length_bytes` bytes, big-endian
fn packet(nals: &[Vec<u8>], length_bytes: usize) -> Vec<u8> {
    let behind = nals.iter().map(|nal| {
        let length = nal.len().to_be_bytes();
        [&length[length.len() - length_bytes..], &nal[..]].concat()
    });

    behind.collect::<Vec<_>>().concat()
}

/// slice_type 1 is a B slice, and 6 a B slice of a picture whose slices
/// are all B. 0 and 5 are P, 2 and 7 I, 3 and 8 SP, 4 and 9 SI
#[test]
fn a_packet_of_h264_holds_a_b_picture_where_a_slice_is_a_b_slice() {
    let h264 = PictureCoding::H264 { length_bytes: 4 };
    let ahead = [
        vec![ACCESS_UNIT_DELIMITER, 0x30],
        vec![SEI, 0x05, 0x01, 0x80],
    ];
    let picture = |slice: Vec<u8>| packet(&[&ahead[..], &[slice]].concat(), 4);

    for slice_type in [1, 6] {
        assert!(holds_a_b_picture(
            h264,
            &picture(slice(SLICE, 0, slice_type))
        ));
    }
    for slice_type in [0, 2, 3, 4, 5, 7, 8, 9] {
        let read = holds_a_b_picture(h264, &picture(slice(SLICE, 0, slice_type)));
        assert!(!read, "slice_type {slice_type}");
    }
    assert!(!holds_a_b_picture(h264, &picture(slice(IDR_SLICE, 0, 7))));

    // the second slice of a picture is a B slice
    let slices = [slice(SLICE, 0, 0), slice(SLICE, 120, 1)];
    assert!(holds_a_b_picture(h264, &packet(&slices, 4)));
}

/// An AVCDecoderConfigurationRecord states the bytes of a NAL unit's
/// length as lengthSizeMinusOne plus 1
#[test]
fn the_nal_units_stand_behind_lengths_of_the_size_the_record_states() {
    for length_bytes in [1, 2, 4] {
        let h264 = PictureCoding::H264 { length_bytes };
        let b = packet(
            &[vec![SEI, 0x05, 0x01, 0x80], slice(SLICE, 0, 1)],
            length_bytes,
        );
        let p = packet(
            &[vec![SEI, 0x05, 0x01, 0x80], slice(SLICE, 0, 0)],
            length_bytes,
        );
        assert!(holds_a_b_picture(h264, &b), "{length_bytes}");
        assert!(!holds_a_b_picture(h264, &p), "{length_bytes}");
    }

    // a length past the packet's end reads what there is
    let h264 = PictureCoding::H264 { length_bytes: 4 };
    let cut = [&[0, 0, 0x10, 0][..], &slice(SLICE, 0, 1)].concat();
    assert!(holds_a_b_picture(h264, &cut));
}

/// A first_mb_in_slice of 2^22 − 1 is 22 bits of 0, a 1 and 22 bits of 0.
/// slice_type 1 and pic_parameter_set_id 0 follow it: 010 and 1. Two zero
/// bytes and a byte of 0x02 stand twice in those bits, and a NAL unit holds
/// an emulation prevention byte 0x03 ahead of each 0x02
#[test]
fn an_emulation_prevention_byte_in_the_slice_header_is_passed_over() {
    let h264 = PictureCoding::H264 { length_bytes: 4 };
    let written = slice(SLICE, (1 << 22) - 1, 1);
    assert_eq!(written[1..7], [0x00, 0x00, 0x02, 0x00, 0x00, 0x02]);
    let escaped = [
        &written[..3],
        &[0x03, 0x02, 0x00, 0x00, 0x03],
        &written[6..],
    ]
    .concat();

    assert!(holds_a_b_picture(h264, &packet(&[escaped], 4)));
}

/// The entry of a track of `codec_id` whose CodecPrivate is `private`
fn entry(codec_id: &str, private: Option<&[u8]>) -> TrackEntry {
    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_TYPE, 1);
    write_element(&mut data, id::CODEC_ID, codec_id.as_bytes());
    if let Some(private) = private {
        write_element(&mut data, id::CODEC_PRIVATE, private);
    }

    TrackEntry::from_source(&data).unwrap()
}

/// The fifth byte of an AVCDecoderConfigurationRecord holds six bits that
/// are 1, then lengthSizeMinusOne
#[test]
fn the_coding_of_a_track_is_read_from_its_codec_id_and_its_record() {
    let record = |fifth: u8| [1, 0x64, 0x00, 0x28, fifth, 0xE1, 0x00, 0x00];

    assert_eq!(
        PictureCoding::of_entry(&entry("V_MPEG4/ISO/AVC", Some(&record(0xFF)))),
        Some(PictureCoding::H264 { length_bytes: 4 })
    );
    assert_eq!(
        PictureCoding::of_entry(&entry("V_MPEG4/ISO/AVC", Some(&record(0xFD)))),
        Some(PictureCoding::H264 { length_bytes: 2 })
    );
    assert_eq!(
        PictureCoding::of_entry(&entry("V_MPEG4/ISO/AVC", None)),
        None
    );
    for codec_id in ["V_MPEG4/ISO/SP", "V_MPEG4/ISO/ASP", "V_MPEG4/ISO/AP"] {
        assert_eq!(
            PictureCoding::of_entry(&entry(codec_id, None)),
            Some(PictureCoding::Mpeg4Part2)
        );
    }
    assert_eq!(PictureCoding::of_entry(&entry("V_MPEG2", None)), None);
}

/// The mux of the picture of the AVI file at `path`, whose B pictures fail
/// the read, as the plan reads a picture carried for its order alone
fn refusing_b_pictures(path: PathBuf) -> Mux {
    let mut job = piped_job(path, 0, &[0]);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.in_decode_order = vec![0];

    job
}

/// The fixture is three seconds of H.264 without B pictures joined to a
/// second with them. Its first B slice is in its 78th packet, as
/// `trace_headers` reads it (`tests/fixtures/README.md`)
#[test]
fn an_avi_whose_h264_has_a_b_picture_after_pictures_without_one_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let job = refusing_b_pictures(fixture_in(dir.path(), "h264-joined.avi"));

    match run(&job) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.contains("packet 78 of track 0"), "{reason}");
            assert!(reason.contains("B picture"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// A picture without B pictures goes out whole: the fixture of H.264, and
/// MPEG-4 Part 2 that ffmpeg encodes without them
#[test]
fn an_avi_whose_picture_has_no_b_picture_goes_through() {
    let dir = tempfile::tempdir().unwrap();
    let mpeg4 = ffmpeg_to_file(
        dir.path(),
        "in.avi",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=25:duration=1",
            "-c:v",
            "mpeg4",
            "-bf",
            "0",
            "-f",
            "avi",
        ],
    );
    let h264 = fixture_in(dir.path(), "h264-mp3.avi");

    for path in [mpeg4, h264] {
        assert_eq!(
            run(&refusing_b_pictures(path)).unwrap(),
            Vec::<String>::new()
        );
    }
}
