//! What the framer reads of an H.264 stream's parameter sets, slice headers
//! and SEI messages through h264-reader, held against units written by
//! hand from the syntax of ITU-T H.264 (`crate::testing`), and against the
//! sets libx264 writes for what it was asked

use std::path::Path;

use h264_reader::Context;
use h264_reader::nal::slice::{PicOrderCountLsb, SliceFamily};
use h264_reader::rbsp::{BitWrite, BitWriter, ByteWriter};

use super::h264_syntax::{
    OrderCountType, PpsUnread, SliceUnread, SpsFacts, first_macroblock, frames_alone,
    holds_a_recovery_point, order_count_type, read_pps, read_slice_head, read_sps, sps_facts,
};
use crate::dovi::NalBuf;
use crate::testing::{
    H264_B_SLICE, H264_I_SLICE, H264_NON_IDR_SLICE, H264_P_SLICE, H264_RECOVERY_POINT,
    H264_RECOVERY_POINT_PAYLOAD, H264_SPS, H264OrderCount, H264Slice, H264Sps, h264_pps, h264_sei,
};

/// What the framer reads of `sps`
fn facts_of(sps: &H264Sps) -> SpsFacts {
    sps_facts(&read_sps(&sps.nal()).unwrap()).unwrap()
}

/// A context that holds `sps` and the PPS of id 0 that names it, whose
/// `bottom_order` says whether a frame's slice states its bottom's count
fn context_of(sps: &H264Sps, bottom_order: bool) -> Context {
    let mut context = Context::default();
    context.put_seq_param_set(read_sps(&sps.nal()).unwrap());
    let pps = read_pps(&context, &h264_pps(0, sps.id, bottom_order)).unwrap();
    context.put_pic_param_set(pps);

    context
}

/// What the framer reads of an SPS is what the SPS was written with: its
/// profile_idc, its constraint flags and level_idc, its frame's size less
/// its cropping, its sample aspect ratio, and a field lasting a tick of its
/// timing, 1001/48000 of a second cut to a whole nanosecond
#[test]
fn an_sps_gives_the_fields_it_was_written_with() {
    let written = H264Sps {
        constraint_flags: 0b0000_1100,
        level_idc: 41,
        ..H264Sps::default()
    };

    assert_eq!(
        facts_of(&written),
        SpsFacts {
            profile: [100, 0b0000_1100, 41],
            width: 1920,
            height: 1080,
            sample_aspect_ratio: Some((1, 1)),
            field_nanos: Some(20_854_166),
        }
    );
}

/// The frame is its coded size less the cropping, whose offsets count
/// chroma samples: two luma samples across in 4:2:0 and 4:2:2, two down
/// in a frame of 4:2:0, and one each way in 4:4:4 and in monochrome. A
/// stream that may hold fields codes the frame's height in pairs of
/// macroblocks, and its offsets down count twice as many rows
#[test]
fn the_frame_is_its_coded_size_less_the_cropping_in_chroma_samples() {
    let cropped = |chroma_format_idc: u32, frames_alone: bool| {
        let sps = H264Sps {
            level_idc: 51,
            chroma_format_idc,
            width_in_mbs: 240,
            height_in_map_units: if frames_alone { 136 } else { 68 },
            frames_alone,
            cropping: Some([2, 6, 4, 4]),
            ..H264Sps::default()
        };
        let facts = facts_of(&sps);
        (facts.width, facts.height)
    };

    // 3840 by 2176, less 8 offsets across and 8 down
    assert_eq!(cropped(1, true), (3824, 2160));
    assert_eq!(cropped(2, true), (3824, 2168));
    assert_eq!(cropped(3, true), (3832, 2168));
    assert_eq!(cropped(0, true), (3832, 2168));
    assert_eq!(cropped(1, false), (3824, 2144));
    let uncropped = H264Sps {
        cropping: None,
        ..H264Sps::default()
    };
    let facts = facts_of(&uncropped);
    assert_eq!((facts.width, facts.height), (1920, 1088));
}

/// The sample aspect ratio of an aspect_ratio_idc of 1 to 16 is that of
/// H.264's table of them. One of 255 is given in the VUI. One of 0, a
/// reserved one, and a VUI without an aspect ratio state none
#[test]
fn the_sample_aspect_ratio_is_that_of_the_table_or_the_vuis_own() {
    let ratio = |aspect_ratio| {
        let sps = H264Sps {
            aspect_ratio,
            ..H264Sps::default()
        };
        facts_of(&sps).sample_aspect_ratio
    };

    assert_eq!(ratio(Some((2, (0, 0)))), Some((12, 11)));
    assert_eq!(ratio(Some((13, (0, 0)))), Some((160, 99)));
    assert_eq!(ratio(Some((14, (0, 0)))), Some((4, 3)));
    assert_eq!(ratio(Some((16, (0, 0)))), Some((2, 1)));
    assert_eq!(ratio(Some((255, (40, 33)))), Some((40, 33)));
    assert_eq!(ratio(Some((0, (0, 0)))), None);
    assert_eq!(ratio(Some((17, (0, 0)))), None);
    assert_eq!(ratio(None), None);
    let without_vui = H264Sps {
        vui: false,
        ..H264Sps::default()
    };
    let facts = facts_of(&without_vui);
    assert_eq!((facts.sample_aspect_ratio, facts.field_nanos), (None, None));
}

/// A field lasts num_units_in_tick over time_scale of a second, cut to a
/// whole nanosecond. Timing of either value 0 states no field, nor does an
/// SPS without timing
#[test]
fn a_field_lasts_a_tick_of_the_vui_timing() {
    let lasts = |timing| {
        let sps = H264Sps {
            timing,
            ..H264Sps::default()
        };
        facts_of(&sps).field_nanos
    };

    assert_eq!(lasts(Some((1, 50))), Some(20_000_000));
    assert_eq!(lasts(Some((1001, 60000))), Some(16_683_333));
    assert_eq!(lasts(Some((0, 25))), None);
    assert_eq!(lasts(Some((1, 0))), None);
    assert_eq!(lasts(None), None);
}

/// The first unit of `kind` in the byte stream `stream`, up to the next
/// start code, without the zero bytes ahead of it
fn first_unit_of(stream: &[u8], kind: u8) -> NalBuf {
    let starts: Vec<usize> = (3..stream.len())
        .filter(|&at| stream[at - 3..at] == [0, 0, 1])
        .collect();
    let first = starts.iter().position(|&at| stream[at] & 0x1F == kind);
    let first = first.expect("a unit of the kind");
    let end = starts.get(first + 1).map_or(stream.len(), |next| next - 3);
    let unit = &stream[starts[first]..end];
    let whole = unit.iter().rposition(|&byte| byte != 0).unwrap();

    unit[..=whole].to_vec()
}

/// The first SPS of the fixture `name` of `tests/fixtures/bare-h264`
fn fixture_sps(name: &str) -> NalBuf {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bare-h264");
    let stream = std::fs::read(fixtures.join(name)).unwrap();

    first_unit_of(&stream, H264_SPS)
}

/// The SPS that libx264 writes reads as what libx264 was asked for: 64 by
/// 48 pixels, the profile, and fields of half a frame at the rate. libx264
/// writes a count of type 2 where it writes no B pictures, and fields of
/// pairs of macroblocks where told the pictures are interlaced. The
/// fixtures' README has the commands
#[test]
fn an_sps_that_libx264_writes_reads_as_what_libx264_was_asked_for() {
    let read = |name| read_sps(&fixture_sps(name)).unwrap();

    let pyramid = read("b-pyramid.h264");
    let facts = sps_facts(&pyramid).unwrap();
    assert_eq!((facts.profile[0], facts.width, facts.height), (100, 64, 48));
    // 1001/48000 of a second, a field at 24000/1001 frames a second
    assert_eq!(facts.field_nanos, Some(20_854_166));
    assert!(matches!(
        order_count_type(&pyramid),
        Some(OrderCountType::Zero { .. })
    ));
    assert!(frames_alone(&pyramid));

    let no_b = read("no-b-pictures.h264");
    let facts = sps_facts(&no_b).unwrap();
    assert_eq!((facts.profile[0], facts.width, facts.height), (77, 64, 48));
    assert_eq!(facts.field_nanos, Some(20_000_000));
    assert!(matches!(
        order_count_type(&no_b),
        Some(OrderCountType::Two { .. })
    ));

    let interlaced = read("mbaff.h264");
    assert!(!frames_alone(&interlaced));
    let facts = sps_facts(&interlaced).unwrap();
    assert_eq!((facts.width, facts.height), (64, 48));
}

/// An SPS of picture order count type 1 reads, and has no count the
/// framer takes
#[test]
fn an_sps_of_order_count_type_1_has_no_count_the_framer_takes() {
    let sps = H264Sps {
        order_count: H264OrderCount::One,
        ..H264Sps::default()
    };

    let read = read_sps(&sps.nal()).unwrap();

    assert_eq!(order_count_type(&read), None);
}

/// An SPS id is 31 at the most, and a PPS id 255. A set of an id past its
/// range does not read. A PPS of an SPS the stream has not given does not
/// read, and says its own id
#[test]
fn a_parameter_set_of_an_id_past_its_range_does_not_read() {
    let sps_of = |id| {
        let sps = H264Sps {
            id,
            ..H264Sps::default()
        };
        read_sps(&sps.nal()).map(|read| read.seq_parameter_set_id.id())
    };
    assert_eq!(sps_of(31), Some(31));
    assert_eq!(sps_of(32), None);

    let context = context_of(&H264Sps::default(), false);
    let pps_of = |id, sps_id| {
        let read = read_pps(&context, &h264_pps(id, sps_id, false));
        read.map(|read| read.pic_parameter_set_id.id())
    };
    assert_eq!(pps_of(255, 0), Ok(255));
    assert_eq!(pps_of(256, 0), Err(PpsUnread::Unreadable));
    assert_eq!(pps_of(7, 1), Err(PpsUnread::UnknownSps { pps_id: 7 }));
    assert_eq!(pps_of(1, 32), Err(PpsUnread::Unreadable));
}

/// An SPS that ends ahead of its fields does not read
#[test]
fn an_sps_that_ends_ahead_of_its_fields_does_not_read() {
    let whole = H264Sps::default().nal();

    assert!(read_sps(&whole[..8]).is_none());
    assert!(read_sps(&whole[..3]).is_none());
}

/// An SPS whose cropping takes more rows than its frame holds does not read.
/// A frame of 68 rows of macroblocks holds 1088 rows. An offset of 545 at
/// the bottom of a frame of 4:2:0 takes 1090
#[test]
fn an_sps_whose_cropping_takes_more_than_its_frame_does_not_read() {
    let cropped = |bottom| {
        let sps = H264Sps {
            cropping: Some([0, 0, 0, bottom]),
            ..H264Sps::default()
        };
        read_sps(&sps.nal()).is_some()
    };

    assert!(cropped(544));
    assert!(!cropped(545));
}

/// The header of a slice gives its type, its PPS, frame_num, idr_pic_id of
/// an IDR picture's slice, pic_order_cnt_lsb, and delta_pic_order_cnt_bottom
/// where the PPS says that a frame's slice states it
#[test]
fn a_slices_header_gives_its_fields() {
    let sps = H264Sps::default();
    let context = context_of(&sps, false);
    let idr = H264Slice {
        idr: Some(3),
        slice_type: H264_I_SLICE,
        ..H264Slice::default()
    };

    let read = read_slice_head(&context, &idr.nal(&sps, false)).unwrap();
    assert_eq!(read.header.slice_type.family, SliceFamily::I);
    assert_eq!(
        (read.pps_id, read.header.idr_pic_id, read.header.frame_num),
        (0, Some(3), 0)
    );

    let p = H264Slice {
        frame_num: 5,
        order_count_lsb: 37,
        ..H264Slice::default()
    };
    let read = read_slice_head(&context, &p.nal(&sps, false)).unwrap();
    assert_eq!(read.header.slice_type.family, SliceFamily::P);
    assert_eq!((read.header.idr_pic_id, read.header.frame_num), (None, 5));
    assert_eq!(
        read.header.pic_order_cnt_lsb,
        Some(PicOrderCountLsb::Frame(37))
    );

    let bottom_first = context_of(&sps, true);
    let b = H264Slice {
        reference: false,
        slice_type: H264_B_SLICE,
        order_count_lsb: 12,
        below: -1,
        ..H264Slice::default()
    };
    let read = read_slice_head(&bottom_first, &b.nal(&sps, true)).unwrap();
    assert_eq!(read.header.slice_type.family, SliceFamily::B);
    assert_eq!(
        read.header.pic_order_cnt_lsb,
        Some(PicOrderCountLsb::FieldsAbsolute {
            pic_order_cnt_lsb: 12,
            delta_pic_order_cnt_bottom: -1,
        })
    );
}

/// A slice that names a PPS the stream has not given does not read, and
/// says the PPS. Nor does a slice that ends ahead of its header's end
#[test]
fn a_slice_of_an_unknown_pps_or_cut_short_does_not_read() {
    let sps = H264Sps::default();
    let context = context_of(&sps, false);
    let of_pps_7 = H264Slice {
        pps_id: 7,
        ..H264Slice::default()
    };

    let unknown = read_slice_head(&context, &of_pps_7.nal(&sps, false));
    assert!(matches!(unknown, Err(SliceUnread::UnknownPps(7))));
    let whole = H264Slice::default().nal(&sps, false);
    let cut = read_slice_head(&context, &whole[..2]);
    assert!(matches!(cut, Err(SliceUnread::Unreadable)));
}

/// The first macroblock of a slice is its first field, read without the
/// stream's sets
#[test]
fn a_slices_first_macroblock_reads_without_the_sets() {
    let sps = H264Sps::default();
    let slice = H264Slice {
        first_macroblock: 99,
        pps_id: 7,
        ..H264Slice::default()
    };

    assert_eq!(first_macroblock(&slice.nal(&sps, false)), Some(99));
    assert_eq!(first_macroblock(&[H264_NON_IDR_SLICE]), None);
}

/// A slice of megabytes reads by its header alone. A header that runs on
/// past 4 KiB does not read: the framer reads no further into a slice. It
/// holds 1,500 operations of memory_management_control_operation 1, each
/// of 8 bits, where a header of the values H.264 allows holds a few
/// hundred bytes at the most
#[test]
fn a_slices_header_is_read_from_the_head_of_the_slice_alone() {
    let sps = H264Sps::default();
    let context = context_of(&sps, false);
    let long_data = [H264Slice::default().nal(&sps, false), vec![0xA5; 4 << 20]].concat();
    assert!(read_slice_head(&context, &long_data).is_ok());

    let marking_of = |operations: u32| {
        let mut w = BitWriter::new(Vec::new());
        // first_mb_in_slice, slice_type, the PPS and frame_num in 4 bits
        w.write_ue(0).unwrap();
        w.write_ue(H264_P_SLICE).unwrap();
        w.write_ue(0).unwrap();
        w.write::<4, u8>(1).unwrap();
        // pic_order_cnt_lsb in 8 bits, no override of the references, no
        // modification of the list
        w.write::<8, u8>(2).unwrap();
        w.write_bit(false).unwrap();
        w.write_bit(false).unwrap();
        // adaptive_ref_pic_marking_mode_flag, then operation 1 of
        // difference_of_pic_nums_minus1 4 again and again, and 0
        w.write_bit(true).unwrap();
        for _ in 0..operations {
            w.write_ue(1).unwrap();
            w.write_ue(4).unwrap();
        }
        w.write_ue(0).unwrap();
        // slice_qp_delta, then the slice's data
        w.write_se(0).unwrap();
        w.write::<8, u8>(0xA5).unwrap();
        w.write_rbsp_trailing_bits().unwrap();
        let mut nal = vec![0x40 | H264_NON_IDR_SLICE];
        std::io::Write::write_all(&mut ByteWriter::new(&mut nal), &w.into_writer()).unwrap();
        nal
    };

    assert!(read_slice_head(&context, &marking_of(100)).is_ok());
    let past_the_head = read_slice_head(&context, &marking_of(4500));
    assert!(matches!(past_the_head, Err(SliceUnread::Unreadable)));
}

/// An SEI holds a recovery point where one of its messages is one (H.264,
/// D.1.7), first or last among them
#[test]
fn an_sei_holds_a_recovery_point_where_one_of_its_messages_is_one() {
    let mut scratch = Vec::new();
    let uuid = [7; 17];
    let recovery_point = (H264_RECOVERY_POINT, &H264_RECOVERY_POINT_PAYLOAD[..]);
    let last = h264_sei(&[(5, &uuid), recovery_point]);
    let first = h264_sei(&[recovery_point, (5, &uuid)]);
    let without = h264_sei(&[(5, &uuid), (1, &[0x12, 0x34])]);

    assert!(holds_a_recovery_point(&last, &mut scratch));
    assert!(holds_a_recovery_point(&first, &mut scratch));
    assert!(!holds_a_recovery_point(&without, &mut scratch));
}

/// An SEI's messages are read up to the first that does not read, as
/// mkvmerge reads them (`src/common/avc/es_parser.cpp`). A recovery point
/// ahead of it counts. A message of a recovery point that does not read
/// counts for nothing
#[test]
fn an_sei_holds_a_recovery_point_read_ahead_of_a_message_that_does_not_read() {
    let mut scratch = Vec::new();
    let recovery_point = (H264_RECOVERY_POINT, &H264_RECOVERY_POINT_PAYLOAD[..]);
    let mut holds = |sei: &[u8]| holds_a_recovery_point(sei, &mut scratch);

    // the recovery point, then a message of 17 bytes cut after 15
    let ahead = h264_sei(&[recovery_point, (5, &[7; 17])]);
    assert!(holds(&ahead[..ahead.len() - 3]));
    // the recovery point alone, whose payload of a byte is cut off
    let alone = h264_sei(&[recovery_point]);
    assert!(!holds(&alone[..3]));
    // a message that states 200 bytes where 3 and the trailing bits follow
    let past_its_end = [0x06, 5, 200, 7, 7, 7, 0x80];
    assert!(!holds(&past_its_end));
    let after_a_recovery_point = [0x06, 6, 1, 0xC4, 5, 200, 7, 7, 7, 0x80];
    assert!(holds(&after_a_recovery_point));
}
