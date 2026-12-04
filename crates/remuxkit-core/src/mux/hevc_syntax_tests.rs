//! What the framer reads of an HEVC stream's parameter sets, slice heads
//! and SEI messages, held against units written by hand from the syntax of
//! ITU-T H.265: the SPS of 7.3.2.2 with the profile_tier_level of 7.3.3
//! and the VUI of E.2.1, the PPS of 7.3.2.3, the slice segment header of
//! 7.3.6.1, and the SEI messages of 7.3.5. The writers here make the units
//! of the other tests of the framer

use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;
use hevc_parser::utils::add_start_code_emulation_prevention_3_byte;

use super::hevc_syntax::{
    PpsFacts, SliceHead, SliceUnread, SpsFacts, pps_facts, slice_head, sps_facts,
    user_data_unregistered,
};
use crate::dovi::NalBuf;
use crate::testing::{self, run_tool};

/// The NAL unit types of H.265, table 7-1, that the tests write
pub(super) const TRAIL_N: u8 = 0;
pub(super) const TRAIL_R: u8 = 1;
pub(super) const RADL_N: u8 = 6;
pub(super) const RADL_R: u8 = 7;
pub(super) const RASL_N: u8 = 8;
pub(super) const RASL_R: u8 = 9;
pub(super) const BLA_W_RADL: u8 = 17;
pub(super) const IDR_W_RADL: u8 = 19;
pub(super) const IDR_N_LP: u8 = 20;
pub(super) const CRA_NUT: u8 = 21;
pub(super) const VPS_NUT: u8 = 32;
pub(super) const SPS_NUT: u8 = 33;
pub(super) const PPS_NUT: u8 = 34;
pub(super) const AUD_NUT: u8 = 35;
pub(super) const EOS_NUT: u8 = 36;
pub(super) const EOB_NUT: u8 = 37;
pub(super) const FD_NUT: u8 = 38;
pub(super) const PREFIX_SEI_NUT: u8 = 39;
pub(super) const SUFFIX_SEI_NUT: u8 = 40;

/// The slice_type of each kind of slice (H.265 table 7-7)
pub(super) const B_SLICE: u64 = 0;
pub(super) const P_SLICE: u64 = 1;
pub(super) const I_SLICE: u64 = 2;

/// The two bytes of a NAL unit header of `kind`, of layer 0 and TemporalId
/// `temporal_id` (H.265 7.3.1.2)
pub(super) fn header(kind: u8, temporal_id: u8) -> [u8; 2] {
    [kind << 1, temporal_id + 1]
}

/// Writes bits of the syntax of H.265 into an RBSP
pub(super) struct Bits(BitstreamIoWriter);

impl Bits {
    pub(super) fn new() -> Bits {
        Bits(BitstreamIoWriter::with_capacity(64))
    }

    pub(super) fn bit(&mut self, bit: bool) -> &mut Bits {
        self.0.write_bit(bit).unwrap();
        self
    }

    /// `value` in `bits` bits, u(n)
    pub(super) fn bits(&mut self, bits: u32, value: u64) -> &mut Bits {
        self.0.write_var(bits, value).unwrap();
        self
    }

    /// `value` as ue(v)
    pub(super) fn ue(&mut self, value: u64) -> &mut Bits {
        self.0.write_ue(value).unwrap();
        self
    }

    /// The unit of `header` with the bits written, rbsp_trailing_bits and
    /// emulation prevention bytes
    pub(super) fn unit(&mut self, header: [u8; 2]) -> NalBuf {
        self.0.write_bit(true).unwrap();
        self.0.byte_align().unwrap();
        let written = std::mem::replace(&mut self.0, BitstreamIoWriter::with_capacity(0));
        let mut nal = [&header[..], &written.into_inner()].concat();
        add_start_code_emulation_prevention_3_byte(&mut nal);

        nal
    }
}

/// The fields of an SPS that the tests choose
#[derive(Debug, Clone)]
pub(super) struct Sps {
    pub(super) id: u64,
    pub(super) max_sub_layers_minus1: u8,
    pub(super) nesting: bool,
    pub(super) tier: bool,
    pub(super) profile_idc: u8,
    pub(super) compatibility: u32,
    /// The progressive, interlaced, non-packed and frame-only flags
    pub(super) source_flags: u8,
    pub(super) level: u8,
    pub(super) chroma_format_idc: u64,
    pub(super) width: u64,
    pub(super) height: u64,
    /// The left, right, top and bottom offsets of the conformance window
    pub(super) window: Option<[u64; 4]>,
    pub(super) bit_depth_luma_minus8: u64,
    pub(super) bit_depth_chroma_minus8: u64,
    pub(super) log2_max_pic_order_cnt_lsb_minus4: u64,
    /// aspect_ratio_idc, and the sample aspect ratio of an idc of 255.
    /// `None` without aspect ratio info
    pub(super) aspect_ratio: Option<(u8, (u16, u16))>,
    /// vui_num_units_in_tick and vui_time_scale. `None` without timing
    pub(super) timing: Option<(u32, u32)>,
    /// Whether the SPS has a VUI
    pub(super) vui: bool,
}

impl Default for Sps {
    /// Main 10 at level 4, a picture of 1920 by 1080 coded as 1920 by 1088
    /// in 4:2:0, a sample aspect ratio of 1:1, and 24000/1001 frames a
    /// second
    fn default() -> Sps {
        Sps {
            id: 0,
            max_sub_layers_minus1: 0,
            nesting: true,
            tier: false,
            profile_idc: 2,
            compatibility: 0x2000_0000,
            source_flags: 0b1001,
            level: 120,
            chroma_format_idc: 1,
            width: 1920,
            height: 1088,
            window: Some([0, 0, 0, 4]),
            bit_depth_luma_minus8: 2,
            bit_depth_chroma_minus8: 2,
            log2_max_pic_order_cnt_lsb_minus4: 4,
            aspect_ratio: Some((1, (0, 0))),
            timing: Some((1001, 24000)),
            vui: true,
        }
    }
}

impl Sps {
    /// The SPS, as H.265 7.3.2.2 lays it out. Each sub-layer has a
    /// profile and a level, and each field the framer does not read is 0
    pub(super) fn nal(&self) -> NalBuf {
        let mut b = Bits::new();
        // sps_video_parameter_set_id
        b.bits(4, 0)
            .bits(3, self.max_sub_layers_minus1.into())
            .bit(self.nesting);
        // general_profile_space, then the tier and the profile
        b.bits(2, 0)
            .bit(self.tier)
            .bits(5, self.profile_idc.into())
            .bits(32, self.compatibility.into())
            .bits(4, self.source_flags.into())
            .bits(32, 0)
            .bits(12, 0)
            .bits(8, self.level.into());
        let sub_layers = u32::from(self.max_sub_layers_minus1);
        for _ in 0..sub_layers {
            // sub_layer_profile_present_flag, sub_layer_level_present_flag
            b.bit(true).bit(true);
        }
        if sub_layers > 0 {
            for _ in sub_layers..8 {
                // reserved_zero_2bits
                b.bits(2, 0);
            }
        }
        for _ in 0..sub_layers {
            // a sub-layer's profile of 88 bits, then its level
            b.bits(32, 0xFFFF_FFFF).bits(32, 0).bits(24, 0).bits(8, 30);
        }
        b.ue(self.id).ue(self.chroma_format_idc);
        if self.chroma_format_idc == 3 {
            // separate_colour_plane_flag
            b.bit(false);
        }
        b.ue(self.width).ue(self.height).bit(self.window.is_some());
        if let Some(window) = self.window {
            for offset in window {
                b.ue(offset);
            }
        }
        b.ue(self.bit_depth_luma_minus8)
            .ue(self.bit_depth_chroma_minus8)
            .ue(self.log2_max_pic_order_cnt_lsb_minus4);
        // sps_sub_layer_ordering_info_present_flag, then the last
        // sub-layer's buffering, reordering and latency
        b.bit(false).ue(4).ue(2).ue(0);
        // the coding and transform block sizes and the transform depths
        b.ue(0).ue(3).ue(0).ue(3).ue(0).ue(0);
        // no scaling list, amp, sample adaptive offset, no PCM, no
        // short-term sets, no long-term pictures, temporal MVP, strong
        // intra smoothing
        b.bit(false).bit(true).bit(true).bit(false).ue(0).bit(false);
        b.bit(true).bit(true).bit(self.vui);
        if self.vui {
            b.bit(self.aspect_ratio.is_some());
            if let Some((idc, (width, height))) = self.aspect_ratio {
                b.bits(8, idc.into());
                if idc == 255 {
                    b.bits(16, width.into()).bits(16, height.into());
                }
            }
            // no overscan, video signal type or chroma location; the
            // neutral chroma, field sequence and frame field info flags,
            // and no default display window
            b.bits(3, 0).bits(3, 0).bit(false);
            b.bit(self.timing.is_some());
            if let Some((units, scale)) = self.timing {
                // no count of ticks a picture order count step, no HRD
                b.bits(32, units.into())
                    .bits(32, scale.into())
                    .bit(false)
                    .bit(false);
            }
            // bitstream_restriction_flag
            b.bit(false);
        }
        // sps_extension_present_flag
        b.bit(false);

        b.unit(header(SPS_NUT, 0))
    }
}

/// A VPS of id 0: its header, its id and the fields after it, all but the
/// id made up
pub(super) fn vps() -> NalBuf {
    let mut nal = header(VPS_NUT, 0).to_vec();
    nal.extend([0x0C, 0x01, 0xFF, 0xFF, 0x22, 0x20, 0x01, 0x02, 0x80]);

    nal
}

/// A PPS of `id` that names SPS `sps_id`, with `extra_bits` of
/// slice_reserved_flag in each slice and pic_output_flag where
/// `output_flag` is set
pub(super) fn pps(id: u64, sps_id: u64, output_flag: bool, extra_bits: u64) -> NalBuf {
    let mut b = Bits::new();
    // dependent_slice_segments_enabled_flag
    b.ue(id)
        .ue(sps_id)
        .bit(false)
        .bit(output_flag)
        .bits(3, extra_bits);
    // sign_data_hiding_enabled_flag, cabac_init_present_flag, the
    // reference indices and the QP, made up
    b.bit(true).bit(false).ue(0).ue(0).ue(1);

    b.unit(header(PPS_NUT, 0))
}

/// The first slice segment of a picture, `kind`, of layer 0 and TemporalId
/// 0, for the default PPS of id 0 and its SPS: `slice_type`, and `lsb` as
/// slice_pic_order_cnt_lsb in 8 bits, which an IDR slice leaves out. `tag`
/// makes the slice's data its own
pub(super) fn slice(kind: u8, slice_type: u64, lsb: u64, tag: u8) -> NalBuf {
    slice_of(kind, 0, slice_type, lsb, tag)
}

/// `slice` of TemporalId `temporal_id`
pub(super) fn slice_of(kind: u8, temporal_id: u8, slice_type: u64, lsb: u64, tag: u8) -> NalBuf {
    let mut b = Bits::new();
    // first_slice_segment_in_pic_flag
    b.bit(true);
    if (16..=23).contains(&kind) {
        // no_output_of_prior_pics_flag
        b.bit(false);
    }
    b.ue(0).ue(slice_type);
    if !matches!(kind, IDR_W_RADL | IDR_N_LP) {
        b.bits(8, lsb);
    }
    // the slice's data, made up
    b.bits(8, tag.into()).bits(8, 0xA5);

    b.unit(header(kind, temporal_id))
}

/// A slice segment of a picture after its first, of `kind`
pub(super) fn later_slice(kind: u8, tag: u8) -> NalBuf {
    let mut b = Bits::new();
    // first_slice_segment_in_pic_flag, then made-up fields
    b.bit(false).bits(8, tag.into()).bits(8, 0x5A);

    b.unit(header(kind, 0))
}

/// A prefix SEI of messages of `payload_type` each with its payload. Each
/// type and size is a byte (H.265 7.3.5)
pub(super) fn sei(kind: u8, messages: &[(u8, &[u8])]) -> NalBuf {
    let mut b = Bits::new();
    for (payload_type, payload) in messages {
        b.bits(8, (*payload_type).into())
            .bits(8, payload.len() as u64);
        for byte in *payload {
            b.bits(8, (*byte).into());
        }
    }

    b.unit(header(kind, 0))
}

/// The default SPS, read
fn default_facts() -> SpsFacts {
    sps_facts(&Sps::default().nal()).unwrap()
}

/// What the framer reads of an SPS is what the SPS was written with: its
/// id, its sub-layers, its general profile, its chroma format and bit
/// depths, the bits of its picture order count, its sample aspect ratio,
/// and a frame of a tick of its timing
#[test]
fn an_sps_gives_the_fields_it_was_written_with() {
    let written = Sps {
        id: 3,
        tier: true,
        level: 153,
        bit_depth_luma_minus8: 0,
        bit_depth_chroma_minus8: 1,
        log2_max_pic_order_cnt_lsb_minus4: 12,
        ..Sps::default()
    };

    let facts = sps_facts(&written.nal()).unwrap();

    assert_eq!(facts.id, 3);
    assert_eq!(
        (facts.max_sub_layers_minus1, facts.temporal_id_nesting),
        (0, true)
    );
    // the profile's space 0, the tier 1 and profile 2: 0b001_00010. The
    // compatibility flags, then the progressive and frame-only flags of
    // the four ahead of 44 bits of 0, then the level
    assert_eq!(
        facts.general_profile,
        [0x22, 0x20, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 153]
    );
    assert_eq!(facts.chroma_format_idc, 1);
    assert_eq!(
        (facts.bit_depth_luma_minus8, facts.bit_depth_chroma_minus8),
        (0, 1)
    );
    assert_eq!(facts.order_count_bits, 16);
    assert_eq!(facts.sample_aspect_ratio, Some((1, 1)));
    // 1001/24000 of a second, cut to a whole nanosecond
    assert_eq!(facts.frame_nanos, Some(41_708_333));
}

/// The picture's size is its size in luma samples less the conformance
/// window, whose offsets count chroma samples: two luma samples across in
/// 4:2:0 and 4:2:2, and two down in 4:2:0 (H.265 table 6-1)
#[test]
fn the_picture_is_its_coded_size_less_the_conformance_window_in_chroma_samples() {
    let facts = default_facts();
    assert_eq!((facts.width, facts.height), (1920, 1080));

    let windowed = |chroma_format_idc: u64, window: [u64; 4]| {
        let sps = Sps {
            chroma_format_idc,
            width: 3840,
            height: 2176,
            window: Some(window),
            ..Sps::default()
        };
        let facts = sps_facts(&sps.nal()).unwrap();
        (facts.width, facts.height)
    };
    assert_eq!(windowed(1, [2, 6, 4, 4]), (3824, 2160));
    assert_eq!(windowed(2, [2, 6, 4, 4]), (3824, 2168));
    assert_eq!(windowed(3, [2, 6, 4, 4]), (3832, 2168));
    assert_eq!(windowed(0, [2, 6, 4, 4]), (3832, 2168));
    let unwindowed = Sps {
        window: None,
        ..Sps::default()
    };
    let facts = sps_facts(&unwindowed.nal()).unwrap();
    assert_eq!((facts.width, facts.height), (1920, 1088));
}

/// A profile_tier_level of sub-layers holds two flags for each, two bits of
/// 0 for each of the eight it does not have, and each sub-layer's profile
/// and level that its flags name (H.265 7.3.3). The fields after it read
/// right past them
#[test]
fn the_fields_after_the_sub_layers_of_the_profile_tier_level_read_right() {
    let written = Sps {
        id: 5,
        max_sub_layers_minus1: 2,
        nesting: false,
        ..Sps::default()
    };

    let facts = sps_facts(&written.nal()).unwrap();

    assert_eq!(
        (
            facts.id,
            facts.max_sub_layers_minus1,
            facts.temporal_id_nesting
        ),
        (5, 2, false)
    );
    assert_eq!((facts.width, facts.height), (1920, 1080));
    assert_eq!(facts.frame_nanos, Some(41_708_333));
}

/// The sample aspect ratio of an aspect_ratio_idc of 1 to 16 is that of
/// table E.1. One of 255 is given in the VUI. One of 0, a reserved one, and
/// a VUI without an aspect ratio state none (H.265 E.2.1)
#[test]
fn the_sample_aspect_ratio_is_that_of_table_e1_or_the_vuis_own() {
    let ratio = |aspect_ratio| {
        let sps = Sps {
            aspect_ratio,
            ..Sps::default()
        };
        sps_facts(&sps.nal()).unwrap().sample_aspect_ratio
    };

    assert_eq!(ratio(Some((2, (0, 0)))), Some((12, 11)));
    assert_eq!(ratio(Some((13, (0, 0)))), Some((160, 99)));
    assert_eq!(ratio(Some((14, (0, 0)))), Some((4, 3)));
    assert_eq!(ratio(Some((16, (0, 0)))), Some((2, 1)));
    assert_eq!(ratio(Some((255, (40, 33)))), Some((40, 33)));
    assert_eq!(ratio(Some((0, (0, 0)))), None);
    assert_eq!(ratio(Some((17, (0, 0)))), None);
    assert_eq!(ratio(None), None);
    let without_vui = Sps {
        vui: false,
        ..Sps::default()
    };
    let facts = sps_facts(&without_vui.nal()).unwrap();
    assert_eq!((facts.sample_aspect_ratio, facts.frame_nanos), (None, None));
}

/// A frame lasts vui_num_units_in_tick over vui_time_scale of a second,
/// cut to a whole nanosecond. An SPS without timing states none
#[test]
fn a_frame_lasts_a_tick_of_the_vui_timing() {
    let lasts = |timing| {
        let sps = Sps {
            timing,
            ..Sps::default()
        };
        sps_facts(&sps.nal()).unwrap().frame_nanos
    };

    assert_eq!(lasts(Some((1, 25))), Some(40_000_000));
    assert_eq!(lasts(Some((1001, 60000))), Some(16_683_333));
    assert_eq!(lasts(Some((125, 2997))), Some(41_708_375));
    assert_eq!(lasts(None), None);
}

/// The first unit of `kind` in the byte stream `stream`, up to the next
/// start code, without the zero bytes ahead of it
fn first_unit_of(stream: &[u8], kind: u8) -> NalBuf {
    let starts: Vec<usize> = (3..stream.len())
        .filter(|&at| stream[at - 3..at] == [0, 0, 1])
        .collect();
    let first = starts.iter().position(|&at| stream[at] >> 1 & 0x3F == kind);
    let first = first.expect("a unit of the kind");
    let end = starts.get(first + 1).map_or(stream.len(), |next| next - 3);
    let unit = &stream[starts[first]..end];
    let whole = unit.iter().rposition(|&byte| byte != 0).unwrap();

    unit[..=whole].to_vec()
}

/// The SPS of the stream that the bundle's libx265 writes of `picture`, a
/// filter graph's source, with `x265` as its params
fn libx265_sps(picture: &str, x265: &str) -> NalBuf {
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("in.hevc");
    let to = stream.to_str().unwrap();
    let args = [
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        picture,
        "-frames:v",
        "2",
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        x265,
        "-f",
        "hevc",
        to,
    ];
    run_tool(&testing::ffmpeg(), &args);
    let bytes = std::fs::read(&stream).unwrap();

    first_unit_of(&bytes, SPS_NUT)
}

/// The SPS that the bundle's libx265 writes reads as what libx265 was asked
/// for. 200 by 90 in 4:2:2 is coded as 200 by 96, whose conformance window
/// takes 6 rows off. A frame at 30000/1001 a second lasts 33,366,666 ns,
/// cut to a whole nanosecond. Told the pictures are interlaced, libx265
/// sets field_seq_flag
#[test]
fn an_sps_that_libx265_writes_reads_as_what_libx265_was_asked_for() {
    let picture = "testsrc2=size=200x90:rate=30000/1001,format=yuv422p12le";
    let sps = libx265_sps(picture, "log-level=error");

    let facts = sps_facts(&sps).unwrap();

    assert_eq!((facts.width, facts.height), (200, 90));
    assert_eq!(facts.frame_nanos, Some(33_366_666));
    assert_eq!(facts.chroma_format_idc, 2);
    assert_eq!(
        (facts.bit_depth_luma_minus8, facts.bit_depth_chroma_minus8),
        (4, 4)
    );
    assert!(!facts.field_seq);
    let fields = libx265_sps(picture, "interlace=tff:log-level=error");
    assert!(sps_facts(&fields).unwrap().field_seq);
}

/// An SPS id is 15 at the most (H.265 7.4.3.2.1). A PPS id is 63 at the
/// most, and the id of its SPS 15 (H.265 7.4.3.3.1). A set of an id past
/// its range does not read
#[test]
fn a_parameter_set_of_an_id_past_its_range_does_not_read() {
    let sps_of = |id| {
        let sps = Sps {
            id,
            ..Sps::default()
        };
        sps_facts(&sps.nal()).map(|facts| facts.id)
    };
    assert_eq!(sps_of(15), Some(15));
    assert_eq!(sps_of(16), None);

    let pps_of = |id, sps_id| {
        let facts = pps_facts(&pps(id, sps_id, false, 0));
        facts.map(|facts| (facts.id, facts.sps_id))
    };
    assert_eq!(pps_of(63, 15), Some((63, 15)));
    assert_eq!(pps_of(64, 0), None);
    assert_eq!(pps_of(0, 16), None);
}

/// An SPS that ends ahead of the fields the framer reads does not read
#[test]
fn an_sps_that_ends_ahead_of_its_fields_does_not_read() {
    let whole = Sps::default().nal();

    assert!(sps_facts(&whole[..16]).is_none());
    assert!(sps_facts(&whole[..3]).is_none());
}

#[test]
fn a_pps_gives_its_id_its_sps_and_what_its_slices_hold() {
    assert_eq!(
        pps_facts(&pps(12, 3, true, 5)),
        Some(PpsFacts {
            id: 12,
            sps_id: 3,
            output_flag_present: true,
            num_extra_slice_header_bits: 5,
        })
    );
    assert_eq!(pps_facts(&pps(0, 0, false, 0)).unwrap().id, 0);
    assert_eq!(pps_facts(&header(PPS_NUT, 0)), None);
}

/// The head of a slice up to slice_pic_order_cnt_lsb: an IRAP picture's
/// slice holds no_output_of_prior_pics_flag, the PPS adds its reserved
/// bits and pic_output_flag, and an IDR picture's slice holds no count
/// (H.265 7.3.6.1)
#[test]
fn a_slices_head_gives_its_pps_its_type_and_the_low_bits_of_its_count() {
    let sps = default_facts();
    let plain = pps_facts(&pps(0, 0, false, 0)).unwrap();
    let head = |slice: &[u8], pps: &PpsFacts| slice_head(slice, |_| Some((pps, &sps)));

    assert_eq!(
        head(&slice(TRAIL_R, P_SLICE, 37, 1), &plain),
        Ok(SliceHead {
            pps_id: 0,
            intra: false,
            order_count_lsb: 37,
        })
    );
    assert_eq!(
        head(&slice(CRA_NUT, I_SLICE, 200, 1), &plain).map(|h| (h.intra, h.order_count_lsb)),
        Ok((true, 200))
    );
    assert_eq!(
        head(&slice(IDR_N_LP, I_SLICE, 0, 1), &plain).map(|h| h.order_count_lsb),
        Ok(0)
    );

    // two reserved bits and pic_output_flag, ahead of slice_type and after
    // it
    let mut b = Bits::new();
    b.bit(true)
        .ue(7)
        .bits(2, 3)
        .ue(B_SLICE)
        .bit(true)
        .bits(8, 99)
        .bits(8, 1);
    let shifted = b.unit(header(TRAIL_N, 0));
    let flagged = pps_facts(&pps(7, 0, true, 2)).unwrap();
    assert_eq!(
        head(&shifted, &flagged),
        Ok(SliceHead {
            pps_id: 7,
            intra: false,
            order_count_lsb: 99,
        })
    );

    // a PPS the stream has not given, and a slice that ends early
    let unknown = slice_head(&slice(TRAIL_R, P_SLICE, 1, 1), |_| None);
    assert_eq!(unknown, Err(SliceUnread::UnknownPps(0)));
    assert_eq!(
        head(&header(TRAIL_R, 0), &plain),
        Err(SliceUnread::Unreadable)
    );
}

/// The payloads of user data unregistered, each from its UUID on. A message
/// of another type, and one shorter than a UUID, give none
#[test]
fn an_sei_gives_the_payloads_of_its_user_data_unregistered() {
    let first: Vec<u8> = (0..20).collect();
    let second: Vec<u8> = (100..117).collect();
    let nal = sei(
        PREFIX_SEI_NUT,
        &[
            (5, &first),
            (4, &[0xB5, 0x00, 0x3C]),
            (5, &[1, 2, 3]),
            (5, &second),
        ],
    );

    assert_eq!(user_data_unregistered(&nal), [first, second]);
    // a size that runs past the SEI ends the walk there
    let mut cut = sei(PREFIX_SEI_NUT, &[(5, &[7; 20]), (5, &[9; 20])]);
    cut.truncate(cut.len() - 4);
    assert_eq!(user_data_unregistered(&cut), [vec![7; 20]]);
}
