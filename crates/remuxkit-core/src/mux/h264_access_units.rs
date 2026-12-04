use h264_reader::Context;
use h264_reader::nal::slice::{
    DecRefPicMarking, FieldPic, MemoryManagementControlOperation, PicOrderCountLsb, SliceFamily,
    SliceHeader,
};

use super::frame_run::Picture;
use super::h264_stream::field_lasts;
use super::h264_syntax::{
    ACCESS_UNIT_DELIMITER, CODED_SLICE_DATA_PARTITION_A, CODED_SLICE_DATA_PARTITION_C,
    CODED_SLICE_EXTENSION, CODED_SLICE_EXTENSION_FOR_A_DEPTH_VIEW_COMPONENT,
    CODED_SLICE_OF_A_NON_IDR_PICTURE, CODED_SLICE_OF_AN_AUXILIARY_CODED_PICTURE,
    CODED_SLICE_OF_AN_IDR_PICTURE, END_OF_SEQUENCE, END_OF_STREAM, FILLER_DATA, OrderCountType,
    PICTURE_PARAMETER_SET, PpsUnread, RESERVED_22, SEQUENCE_PARAMETER_SET,
    SUBSET_SEQUENCE_PARAMETER_SET, SUPPLEMENTAL_ENHANCEMENT_INFORMATION, SliceRead, SliceUnread,
    SpsFacts, UNSPECIFIED_0, UNSPECIFIED_31, first_macroblock, holds_a_recovery_point,
    order_count_type, read_pps, read_slice_head, read_sps, reference_idc, sps_facts, tick_nanos,
    unit_type,
};
use super::nal_stream::{AccessUnitRules, UnitPlace};
use crate::dovi::{Nal, NalBuf};

/// The span of the counts of one epoch of a run. An IDR picture that is no
/// keyframe, and a picture of memory_management_control_operation 5, count
/// from 0 again and start an epoch. A decoder shows each picture of an
/// epoch ahead of those of the next. The counts of an epoch lie within the
/// span, so that each lies past the counts of the epoch before
const EPOCH: i64 = 1 << 33;

/// The parameter sets of a stream: the latest of each id, in the order the
/// ids first came in
#[derive(Debug, Default)]
pub(super) struct ParameterSets {
    pub(super) sequence: Vec<(u8, NalBuf)>,
    pub(super) picture: Vec<(u8, NalBuf)>,
}

impl ParameterSets {
    /// Each SPS, then each PPS, each behind a length of four bytes
    fn with_lengths(&self) -> Vec<u8> {
        let sequences = self.sequence.iter().map(|(_, nal)| nal);
        let pictures = self.picture.iter().map(|(_, nal)| nal);
        let mut out = Vec::new();
        for nal in sequences.chain(pictures) {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }

        out
    }
}

/// Keeps `nal` as the set of `id` among `sets`. Returns whether `sets` held
/// no set of that id, or one of other bytes
fn keep_set(sets: &mut Vec<(u8, NalBuf)>, id: u8, nal: Nal) -> bool {
    match sets.iter_mut().find(|(of, _)| *of == id) {
        Some((_, kept)) if kept[..] == *nal => false,
        Some((_, kept)) => {
            *kept = nal.to_vec();
            true
        }
        None => {
            sets.push((id, nal.to_vec()));
            true
        }
    }
}

/// Keeps `nal`, a set of `id`, among the sets of the configuration record
/// `record`, once `keyframes` keyframes are read. Ahead of the first
/// keyframe the latest set of each id stays. Of an id that first comes
/// after it, the first set stays, until the second keyframe
fn keep_in_the_record(record: &mut Vec<(u8, NalBuf)>, id: u8, nal: Nal, keyframes: u64) {
    let held = record.iter().any(|(of, _)| *of == id);
    match keyframes {
        0 => {
            keep_set(record, id, nal);
        }
        1 if !held => record.push((id, nal.to_vec())),
        _ => {}
    }
}

/// What a slice says of its picture. The first slice of a picture differs
/// from the slice before in one of these. H.264 holds each the same over
/// the slices of a picture
#[derive(Debug, Clone, PartialEq, Eq)]
enum SliceOf {
    /// A slice whose PPS the stream has not given
    UnknownSets { first_macroblock: u32 },
    Picture {
        frame_num: u16,
        pps_id: u8,
        /// Whether nal_ref_idc is 0
        unreferenced: bool,
        /// idr_pic_id, of a slice of an IDR picture
        idr: Option<u32>,
        /// pic_order_cnt_lsb and delta_pic_order_cnt_bottom, of type 0
        order_count: Option<(u32, i32)>,
    },
}

impl SliceOf {
    fn of(read: &SliceRead, reference: bool) -> SliceOf {
        let header = &read.header;

        SliceOf::Picture {
            frame_num: header.frame_num,
            pps_id: read.pps_id,
            unreferenced: !reference,
            idr: header.idr_pic_id,
            order_count: order_count_fields(header),
        }
    }

    /// Whether `next`, the slice after this one, is of the same picture. A
    /// slice whose PPS the stream has not given is of the picture ahead of
    /// it where both are such slices and its first macroblock is not the
    /// picture's first
    fn continued_by(&self, next: &SliceOf) -> bool {
        match (self, next) {
            (SliceOf::UnknownSets { .. }, SliceOf::UnknownSets { first_macroblock }) => {
                *first_macroblock != 0
            }
            (SliceOf::Picture { .. }, SliceOf::Picture { .. }) => self == next,
            _ => false,
        }
    }
}

/// pic_order_cnt_lsb and delta_pic_order_cnt_bottom of the slice of
/// `header`. `None` for a slice of a count of type 2. A frame's slice
/// without delta_pic_order_cnt_bottom holds it as 0
fn order_count_fields(header: &SliceHeader) -> Option<(u32, i32)> {
    match &header.pic_order_cnt_lsb {
        Some(PicOrderCountLsb::Frame(lsb)) => Some((*lsb, 0)),
        Some(PicOrderCountLsb::FieldsAbsolute {
            pic_order_cnt_lsb,
            delta_pic_order_cnt_bottom,
        }) => Some((*pic_order_cnt_lsb, *delta_pic_order_cnt_bottom)),
        Some(PicOrderCountLsb::FieldsDelta(_)) | None => None,
    }
}

/// Whether the slice of `header` holds a memory_management_control_operation
/// of 5. Its picture's count then starts again from 0
fn ends_the_references(header: &SliceHeader) -> bool {
    let Some(DecRefPicMarking::Adaptive(operations)) = &header.dec_ref_pic_marking else {
        return false;
    };

    (operations.iter()).any(|operation| {
        matches!(
            operation,
            MemoryManagementControlOperation::AllRefPicturesUnused
        )
    })
}

/// Whether the slice of `header` is a slice of its primary picture's first
/// macroblock. A primary picture holds each macroblock once. The slices of
/// a redundant picture, of redundant_pic_cnt above 0, are none. Nor are the
/// slices of an SPS that codes the colour planes apart, since each plane's
/// slices start at macroblock 0
fn of_the_first_macroblock(header: &SliceHeader) -> bool {
    let primary = header.redundant_pic_cnt.is_none_or(|count| count == 0);

    header.first_mb_in_slice == 0 && primary && header.colour_plane.is_none()
}

/// What the framer takes of the first slice of a picture
#[derive(Debug)]
struct FirstSlice {
    idr: bool,
    /// Whether the slice is an I or an SI slice
    intra: bool,
    /// Whether other pictures refer to the picture: nal_ref_idc is not 0
    reference: bool,
    frame_num: i64,
    /// pic_order_cnt_lsb and delta_pic_order_cnt_bottom, of type 0
    order_count: Option<(u32, i32)>,
    /// Whether a memory_management_control_operation of 5 ends the
    /// references after the picture
    ends: bool,
    counted_by: OrderCountType,
    /// The nanoseconds a field lasts by the SPS's timing, as mkvmerge times
    /// it
    field_nanos: u64,
    /// What the SPS says, where the stream has no keyframe yet
    sps: Option<SpsFacts>,
}

impl FirstSlice {
    /// What the framer takes of `read`. `describing` says whether it takes
    /// what the SPS says. `None` for an SPS of picture order count type 1
    fn of(read: &SliceRead, reference: bool, describing: bool) -> Option<FirstSlice> {
        let header = &read.header;

        Some(FirstSlice {
            idr: header.idr_pic_id.is_some(),
            intra: matches!(header.slice_type.family, SliceFamily::I | SliceFamily::SI),
            reference,
            frame_num: header.frame_num.into(),
            order_count: order_count_fields(header),
            ends: ends_the_references(header),
            counted_by: order_count_type(read.sps)?,
            field_nanos: field_lasts(tick_nanos(read.sps)),
            sps: describing.then(|| sps_facts(read.sps)).flatten(),
        })
    }
}

/// The picture order count of H.264, of frames, for each picture in the
/// order decoded
#[derive(Debug, Default)]
struct OrderCounts {
    /// PicOrderCntMsb and pic_order_cnt_lsb of the last reference picture.
    /// A count of type 0 follows from them
    reference: (i64, i64),
    /// frame_num and FrameNumOffset of the last picture. A count of type 2
    /// follows from them
    frame: (i64, i64),
    /// The epoch of the run being read
    epoch: i64,
}

impl OrderCounts {
    /// The count that ranks the picture of `first`, its first slice, among
    /// the pictures of its run. A keyframe starts the run
    fn count(&mut self, first: &FirstSlice, keyframe: bool) -> i64 {
        let count = match first.counted_by {
            OrderCountType::Zero { lsb_bits } => self.of_type_0(first, lsb_bits),
            OrderCountType::Two { frame_num_bits } => self.of_type_2(first, frame_num_bits),
        };
        if keyframe {
            self.epoch = 0;
        } else if first.idr || first.ends {
            self.epoch = self.epoch.saturating_add(1);
        }

        self.epoch.saturating_mul(EPOCH).saturating_add(count)
    }

    /// The count of type 0 of the picture of `first`, the lower of its top
    /// and bottom counts. Where pic_order_cnt_lsb, of `lsb_bits` bits,
    /// wraps from that of the last reference picture, the high part of the
    /// count moves by its span. A picture that ends the references counts
    /// 0, and so does its top for the next
    fn of_type_0(&mut self, first: &FirstSlice, lsb_bits: u32) -> i64 {
        let (lsb, below) = first.order_count.unwrap_or_default();
        let (lsb, below) = (i64::from(lsb), i64::from(below));
        let (previous_msb, previous_lsb) = match first.idr {
            true => (0, 0),
            false => self.reference,
        };
        let span = 1i64 << lsb_bits;
        let msb = if lsb < previous_lsb && previous_lsb - lsb >= span / 2 {
            previous_msb.saturating_add(span)
        } else if lsb > previous_lsb && lsb - previous_lsb > span / 2 {
            previous_msb.saturating_sub(span)
        } else {
            previous_msb
        };
        let top = msb.saturating_add(lsb);
        let count = top.min(top.saturating_add(below));
        if first.ends {
            self.reference = (0, top.saturating_sub(count));
            return 0;
        }
        if first.reference {
            self.reference = (msb, lsb);
        }

        count
    }

    /// The count of type 2 of the picture of `first`: twice its frame_num
    /// from the start of its sequence, less 1 for a picture no other refers
    /// to. Where frame_num, of `frame_num_bits` bits, wraps, the frames
    /// before it count its span more. A picture that ends the references
    /// counts 0, and frame_num counts from 0 after it
    fn of_type_2(&mut self, first: &FirstSlice, frame_num_bits: u32) -> i64 {
        let (previous_num, previous_offset) = self.frame;
        let offset = match first.idr {
            true => 0,
            false if previous_num > first.frame_num => {
                previous_offset.saturating_add(1 << frame_num_bits)
            }
            false => previous_offset,
        };
        let count = match first.idr {
            true => 0,
            false => {
                let doubled = offset.saturating_add(first.frame_num).saturating_mul(2);
                doubled - i64::from(!first.reference)
            }
        };
        if first.ends {
            self.frame = (0, 0);
            return 0;
        }
        self.frame = (first.frame_num, offset);

        count
    }
}

/// The rules of ITU-T H.264 for the units of a bare H.264 stream, as
/// mkvmerge's AVC reader takes them (`src/common/avc/es_parser.cpp`)
/// [measured].
///
/// A picture's first slice is a slice whose frame_num, PPS, nal_ref_idc
/// being 0, IDR picture, idr_pic_id or count of type 0 differs from the
/// slice before. A slice of the picture's first macroblock is a picture's
/// first slice too, where the picture being read holds one. An access unit
/// starts at a picture's first slice, and at another unit that comes ahead
/// of a picture, where a picture came since the access unit being read
/// started. Units of types 0, 19 and 22 to 31 join the access unit being
/// read. Delimiters, ends of a sequence and of the stream, and filler data
/// are left out.
///
/// A keyframe is an IDR picture whose first slice is an I or SI slice, and
/// a picture that follows a recovery point. Once a new set or a set of new
/// bytes comes after the stream's first sets, each keyframe gets every set
/// ahead of it, in place of its own. The frames of each picture that is
/// kept last as long as those of the first keyframe.
///
/// The rules also gather what the track's entry is made of: the sets of
/// its configuration record, and what the SPS of the first keyframe says
#[derive(Debug, Default)]
pub(super) struct H264AccessUnits {
    /// The sets the slices are read by
    context: Context,
    pub(super) sets: ParameterSets,
    /// The sets of the configuration record: the latest set of each id
    /// ahead of the first keyframe's first slice, and the first set of each
    /// id that first comes after it, ahead of the second keyframe's first
    /// slice
    pub(super) record_sets: ParameterSets,
    /// What the SPS that the first keyframe's first slice names through its
    /// PPS says. It describes the stream
    pub(super) first_keyframe_sps: Option<SpsFacts>,
    /// The nanoseconds a field of the first keyframe lasts
    first_keyframe_field_nanos: u64,
    /// Whether an SPS and a PPS came, and then a unit that is no set, no
    /// delimiter, no end and no filler data. mkvmerge holds its
    /// configuration record ready from then on
    ready: bool,
    /// Whether a new set, or a set of new bytes, came once `ready`
    sets_changed: bool,
    /// Whether a picture came since the access unit being read started
    pictured: bool,
    /// Whether a unit other than a slice, filler data or a unit that joins
    /// the access unit being read came since the last slice
    since_slice: bool,
    last_slice: Option<SliceOf>,
    /// Whether the picture being read holds a slice of its first macroblock
    holds_the_first_macroblock: bool,
    /// Whether a recovery point came since the last picture started
    recovery_point: bool,
    counts: OrderCounts,
    /// The keyframes read so far
    keyframes: u64,
    /// The payload of each SEI message while it is read
    scratch: Vec<u8>,
}

impl H264AccessUnits {
    /// Holds the configuration record ready where an SPS and a PPS came
    fn ready_where_the_sets_came(&mut self) {
        let sets = &self.sets;
        self.ready |= !sets.sequence.is_empty() && !sets.picture.is_empty();
    }

    /// What a unit that comes ahead of a picture is to the access units. It
    /// starts one where a picture came since the one being read started
    fn ahead_of_a_picture(&mut self) -> UnitPlace {
        self.since_slice = true;
        if !self.pictured {
            return UnitPlace::Joins(None);
        }

        self.pictured = false;
        UnitPlace::Starts(None)
    }

    fn sequence_set(&mut self, nal: Nal) -> Result<UnitPlace, String> {
        let Some(sps) = read_sps(nal) else {
            return Ok(UnitPlace::Unread);
        };
        if order_count_type(&sps).is_none() {
            return Err(
                "is an SPS of picture order count type 1, which remuxkit's framer does not read"
                    .to_owned(),
            );
        }
        let id = sps.seq_parameter_set_id.id();
        let new = keep_set(&mut self.sets.sequence, id, nal);
        self.sets_changed |= new && self.ready;
        let record = &mut self.record_sets.sequence;
        keep_in_the_record(record, id, nal, self.keyframes);
        self.context.put_seq_param_set(sps);

        Ok(self.ahead_of_a_picture())
    }

    fn picture_set(&mut self, nal: Nal) -> Result<UnitPlace, String> {
        let pps = match read_pps(&self.context, nal) {
            Ok(pps) => pps,
            // a stream cut ahead of its first keyframe may give a PPS ahead
            // of its SPS. The PPS is left out, and so are the pictures that
            // name it. A PPS of an id given before does not read. The slices
            // of that id would be read by a set that is no longer the
            // stream's
            Err(PpsUnread::UnknownSps { pps_id }) if self.keyframes == 0 => {
                let given = self.sets.picture.iter().any(|(of, _)| *of == pps_id);
                if given {
                    return Ok(UnitPlace::Unread);
                }
                self.since_slice = true;
                return Ok(UnitPlace::LeftOut);
            }
            Err(_) => return Ok(UnitPlace::Unread),
        };
        let id = pps.pic_parameter_set_id.id();
        let new = keep_set(&mut self.sets.picture, id, nal);
        self.sets_changed |= new && self.ready;
        let record = &mut self.record_sets.picture;
        keep_in_the_record(record, id, nal, self.keyframes);
        self.context.put_pic_param_set(pps);

        Ok(self.ahead_of_a_picture())
    }

    /// What a unit of a slice is to the access units
    fn slice(&mut self, nal: Nal) -> Result<UnitPlace, String> {
        self.ready_where_the_sets_came();
        let reference = reference_idc(nal) != 0;
        let (of, first, at_the_first_macroblock) = match read_slice_head(&self.context, nal) {
            Ok(read) if read.header.field_pic != FieldPic::Frame => {
                return Err(
                    "is a slice of a field, and remuxkit's framer reads frames alone".to_owned(),
                );
            }
            Ok(read) => {
                let first = FirstSlice::of(&read, reference, self.keyframes == 0);
                let Some(first) = first else {
                    return Ok(UnitPlace::Unread);
                };
                let at_the_first_macroblock = of_the_first_macroblock(&read.header);
                let of = SliceOf::of(&read, reference);
                (of, Some(first), at_the_first_macroblock)
            }
            Err(SliceUnread::Unreadable) => return Ok(UnitPlace::Unread),
            // a picture ahead of the first keyframe may lack its sets
            Err(SliceUnread::UnknownPps(_)) if self.keyframes == 0 => {
                let Some(first_macroblock) = first_macroblock(nal) else {
                    return Ok(UnitPlace::Unread);
                };
                (SliceOf::UnknownSets { first_macroblock }, None, false)
            }
            Err(SliceUnread::UnknownPps(id)) => {
                return Err(format!(
                    "is a slice that names PPS {id}, which the stream has not given"
                ));
            }
        };

        let continued = (self.last_slice.as_ref()).is_some_and(|last| last.continued_by(&of));
        let repeats_the_first_macroblock =
            at_the_first_macroblock && self.holds_the_first_macroblock;
        // a slice of a PPS that the stream has not given starts a picture
        // behind a unit. The picture is left out
        let behind_a_unit = first.is_none() && self.since_slice;
        let continues = continued && !repeats_the_first_macroblock && !behind_a_unit;
        if continues && self.since_slice {
            return Err(
                "is a slice of the picture ahead of the unit before it, which remuxkit's framer \
                 does not read"
                    .to_owned(),
            );
        }
        self.since_slice = false;
        self.last_slice = Some(of);
        if continues {
            self.holds_the_first_macroblock |= at_the_first_macroblock;
            return Ok(UnitPlace::Joins(None));
        }

        self.holds_the_first_macroblock = at_the_first_macroblock;
        let picture = match first {
            Some(first) => self.picture(first)?,
            None => self.unready_picture(),
        };
        let starts = std::mem::replace(&mut self.pictured, true);

        Ok(match starts {
            true => UnitPlace::Starts(Some(picture)),
            false => UnitPlace::Joins(Some(picture)),
        })
    }

    /// The picture whose first slice is `first`. Pictures ahead of the
    /// first keyframe are left out. A keyframe gets every set ahead of it
    /// once the sets changed. Fails for a picture whose frame lasts another
    /// time than the first keyframe's, since the stream's frames lie one
    /// spacing apart
    fn picture(&mut self, first: FirstSlice) -> Result<Picture, String> {
        let keyframe = self.recovery_point || (first.idr && first.intra);
        self.recovery_point = false;
        let order = self.counts.count(&first, keyframe);
        let left_out = !keyframe && self.keyframes == 0;
        if keyframe && self.keyframes == 0 {
            self.first_keyframe_sps = first.sps;
            self.first_keyframe_field_nanos = first.field_nanos;
        }
        if !left_out && first.field_nanos != self.first_keyframe_field_nanos {
            return Err(
                "is a slice that names an SPS whose frames last another time than those of the \
                 stream's first keyframe, which remuxkit's framer does not read"
                    .to_owned(),
            );
        }
        let ahead = match keyframe && self.sets_changed {
            true => self.sets.with_lengths(),
            false => Vec::new(),
        };
        self.keyframes += u64::from(keyframe);

        Ok(Picture {
            order,
            keyframe,
            discardable: !first.reference,
            left_out,
            ahead,
        })
    }

    /// A picture whose slices name a PPS that the stream has not given. It
    /// lies ahead of the first keyframe, and is left out. It ends a
    /// recovery point ahead of it
    fn unready_picture(&mut self) -> Picture {
        self.recovery_point = false;

        Picture {
            order: 0,
            keyframe: false,
            discardable: false,
            left_out: true,
            ahead: Vec::new(),
        }
    }
}

impl AccessUnitRules for H264AccessUnits {
    fn place(&mut self, nal: Nal) -> Result<UnitPlace, String> {
        if nal.is_empty() {
            return Ok(UnitPlace::Unread);
        }

        match unit_type(nal) {
            FILLER_DATA => Ok(UnitPlace::LeftOut),
            ACCESS_UNIT_DELIMITER | END_OF_SEQUENCE | END_OF_STREAM => {
                self.since_slice = true;
                Ok(UnitPlace::LeftOut)
            }
            CODED_SLICE_OF_A_NON_IDR_PICTURE | CODED_SLICE_OF_AN_IDR_PICTURE => self.slice(nal),
            // mkvmerge leaves out partitions B and C [measured], which
            // the output would lose
            CODED_SLICE_DATA_PARTITION_A..=CODED_SLICE_DATA_PARTITION_C => {
                Err("is a slice data partition, which remuxkit's framer does not read".to_owned())
            }
            // mkvmerge puts a second view's slices in the next picture's
            // block [measured]
            SUBSET_SEQUENCE_PARAMETER_SET
            | CODED_SLICE_EXTENSION
            | CODED_SLICE_EXTENSION_FOR_A_DEPTH_VIEW_COMPONENT => Err(
                "is a unit of a second view or layer, which remuxkit's framer does not read"
                    .to_owned(),
            ),
            SEQUENCE_PARAMETER_SET => self.sequence_set(nal),
            PICTURE_PARAMETER_SET => self.picture_set(nal),
            SUPPLEMENTAL_ENHANCEMENT_INFORMATION => {
                self.recovery_point |= holds_a_recovery_point(nal, &mut self.scratch);
                self.ready_where_the_sets_came();
                Ok(self.ahead_of_a_picture())
            }
            // units of these types follow a picture's first slice, and join
            // its access unit. The slices of an auxiliary coded picture go
            // with their primary picture. mkvmerge puts such units ahead of
            // the next picture [measured]
            UNSPECIFIED_0
            | CODED_SLICE_OF_AN_AUXILIARY_CODED_PICTURE
            | RESERVED_22..=UNSPECIFIED_31 => {
                self.ready_where_the_sets_came();
                Ok(UnitPlace::Joins(None))
            }
            // the units of other types, as mkvmerge takes them [measured]:
            // each starts an access unit, and stays ahead of the next
            // picture
            _ => {
                self.ready_where_the_sets_came();
                Ok(self.ahead_of_a_picture())
            }
        }
    }

    fn gives_way_to_the_units_ahead(&self, nal: Nal) -> bool {
        let sets = [SEQUENCE_PARAMETER_SET, PICTURE_PARAMETER_SET];

        !nal.is_empty() && sets.contains(&unit_type(nal))
    }
}
