//! The keyframes of MPEG-4 part 2 as hand-written units of ISO/IEC 14496-2
//! state them: a video object layer, then VOPs

use super::mpeg4_vop::VopTimes;

/// The start code of a video object layer, and that of a VOP (ISO/IEC
/// 14496-2, 6.2.3 and 6.2.5)
const LAYER_START: [u8; 4] = [0, 0, 1, 0x20];
const VOP_START: [u8; 4] = [0, 0, 1, 0xB6];

/// `fields`, each a value and its width in bits, one after another from
/// the first byte's highest bit, filled to a byte's end with 0s
fn packed(fields: &[(u32, u32)]) -> Vec<u8> {
    let mut bits = Vec::new();
    for (value, width) in fields {
        bits.extend((0..*width).rev().map(|at| value >> at & 1 == 1));
    }
    let byte = |eight: &[bool]| {
        let set = eight.iter().enumerate().filter(|(_, bit)| **bit);
        set.fold(0u8, |byte, (at, _)| byte | 0x80 >> at)
    };

    bits.chunks(8).map(byte).collect()
}

/// A video object layer with a layer identifier of verid 2 and VBV
/// parameters, of 1s, ahead of a vop_time_increment_resolution of 30,000.
/// Its VOPs state 15 bits of time increment (ISO/IEC 14496-2, 6.2.3). A
/// layer of `grey` shape, 3, states 4 bits of shape extension for its
/// verid
fn layer_of(grey: bool) -> Vec<u8> {
    let vbv_parameters = [
        (0x7FFF, 15),
        (1, 1),
        (0x7FFF, 15),
        (1, 1),
        (0x7FFF, 15),
        (1, 1),
        (0b111, 3),
        (0x7FF, 11),
        (1, 1),
        (0x7FFF, 15),
        (1, 1),
    ];
    // random_accessible_vol, video_object_type_indication,
    // is_object_layer_identifier, verid, priority, aspect_ratio_info, then
    // vol_control_parameters, chroma_format, low_delay and vbv_parameters
    let mut fields = vec![
        (0, 1),
        (1, 8),
        (1, 1),
        (2, 4),
        (1, 3),
        (1, 4),
        (1, 1),
        (1, 2),
        (0, 1),
        (1, 1),
    ];
    fields.extend(vbv_parameters);
    // the shape, a marker bit, the resolution, a marker bit and
    // fixed_vop_rate
    match grey {
        true => fields.extend([(3, 2), (0, 4)]),
        false => fields.push((0, 2)),
    }
    fields.extend([(1, 1), (30_000, 16), (1, 1), (0, 1)]);

    [&LAYER_START[..], &packed(&fields)].concat()
}

/// A layer of a rectangular shape (`layer_of`)
fn layer() -> Vec<u8> {
    layer_of(false)
}

/// A VOP of `coding_type` of the layer's 15 bits of time increment, whose
/// vop_coded is `coded`, and whose next bit is `after`. The bits ahead of
/// vop_coded are vop_coding_type, a modulo_time_base of 0, a marker bit,
/// vop_time_increment and a marker bit (ISO/IEC 14496-2, 6.2.5)
fn vop(coding_type: u32, coded: u32, after: u32) -> Vec<u8> {
    let fields = [
        (coding_type, 2),
        (0, 1),
        (1, 1),
        (12_345, 15),
        (1, 1),
        (coded, 1),
        (after, 1),
        (0b1111, 4),
    ];

    [&VOP_START[..], &packed(&fields)].concat()
}

/// A frame is a keyframe where its first VOP is an I-VOP that is coded.
/// The layer of the stream's format states the bits of the VOPs' times,
/// read past its identifier and its VBV parameters
#[test]
fn a_coded_i_vop_is_a_keyframe_by_the_time_increment_its_layer_states() {
    let mut times = VopTimes::new(&layer());

    assert!(times.is_keyframe(&vop(0, 1, 0)));
    assert!(!times.is_keyframe(&vop(0, 0, 1)));
    assert!(!times.is_keyframe(&vop(1, 1, 0)));
    assert!(!times.is_keyframe(&[0, 0, 1, 0xB3, 0, 0]));
}

/// A layer in a frame ahead of its first VOP states the bits of the times
/// of that VOP and the VOPs after it
#[test]
fn a_layer_in_a_frame_counts_for_its_vop_and_the_vops_after_it() {
    let mut times = VopTimes::new(&[]);

    assert!(!times.is_keyframe(&[layer(), vop(0, 0, 1)].concat()));
    assert!(!times.is_keyframe(&vop(0, 0, 1)));
    assert!(times.is_keyframe(&vop(0, 1, 0)));
}

/// A layer of grey shape and of a verid past 1 states 4 bits of shape
/// extension ahead of its time increment's resolution
#[test]
fn a_grey_layers_shape_extension_is_passed_over_to_its_time_increment() {
    let mut times = VopTimes::new(&layer_of(true));

    assert!(times.is_keyframe(&vop(0, 1, 0)));
    assert!(!times.is_keyframe(&vop(0, 0, 1)));
}
