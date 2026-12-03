use bitvec_helpers::bitstream_io_reader::BsIoSliceReader;
use hevc_parser::utils::clear_start_code_emulation_prevention_3_byte;
use muxkit::{Packet, TrackEntry, id};

use super::MuxError;

/// The start code of a VOP of MPEG-4 Part 2. The two bits after it are the
/// VOP's vop_coding_type (`decode_vop_header`,
/// `libavcodec/mpeg4videodec.c`)
const VOP_START: [u8; 4] = [0, 0, 1, 0xB6];

/// The vop_coding_type of a B-VOP. An I-VOP is 0, a P-VOP 1 and an S-VOP 3
const B_VOP: u8 = 2;

/// The nal_unit_types of H.264 whose NAL unit starts with a slice header:
/// a slice of a picture that is not IDR, a slice data partition A, and a
/// slice of an IDR picture
const SLICE_NAL_UNIT_TYPES: [u8; 3] = [1, 2, 5];

/// The slice_types of a B slice. A slice_type of 5 or more is the type
/// less 5, and says that every slice of the picture has it
/// (`ff_h264_golomb_to_pict_type`, `libavcodec/h264data.c`)
const B_SLICE_TYPES: [u64; 2] = [1, 6];

/// The bytes of a slice's NAL unit after its header that the read takes.
/// first_mb_in_slice and slice_type come first in the slice header, and
/// both fit in six bytes of the RBSP. The rest leaves room for emulation
/// prevention bytes
const SLICE_HEAD_BYTES: usize = 16;

/// The CodecID of H.264
const AVC: &str = "V_MPEG4/ISO/AVC";

/// The CodecIDs of MPEG-4 Part 2
const MPEG4_PART_2: [&str; 3] = ["V_MPEG4/ISO/SP", "V_MPEG4/ISO/ASP", "V_MPEG4/ISO/AP"];

/// The coding of a picture track whose packets are read for B pictures
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PictureCoding {
    /// MPEG-4 Part 2. A packet holds a VOP, or several of a packed
    /// bitstream
    Mpeg4Part2,
    /// H.264. A packet holds NAL units, each behind its length of
    /// `length_bytes` bytes
    H264 { length_bytes: usize },
}

impl PictureCoding {
    /// The coding of the track of `entry`. `None` for another codec, and
    /// for H.264 without the record its CodecPrivate holds. That record is
    /// an AVCDecoderConfigurationRecord. The low two bits of its fifth byte
    /// are lengthSizeMinusOne
    pub(super) fn of_entry(entry: &TrackEntry) -> Option<PictureCoding> {
        let codec_id = String::from_utf8_lossy(entry.child(id::CODEC_ID)?);
        let codec_id = codec_id.trim_end_matches('\0');
        if MPEG4_PART_2.contains(&codec_id) {
            return Some(PictureCoding::Mpeg4Part2);
        }

        let record = entry.codec_private().filter(|_| codec_id == AVC)?;
        let length_bytes = usize::from(record.get(4)? & 0x03) + 1;

        Some(PictureCoding::H264 { length_bytes })
    }
}

/// Whether `packet`, a packet of a track of `coding`, holds a B picture
pub(super) fn holds_a_b_picture(coding: PictureCoding, packet: &[u8]) -> bool {
    match coding {
        PictureCoding::Mpeg4Part2 => (packet.windows(VOP_START.len() + 1))
            .any(|bytes| bytes[..VOP_START.len()] == VOP_START && bytes[4] >> 6 == B_VOP),
        PictureCoding::H264 { length_bytes } => holds_a_b_slice(packet, length_bytes),
    }
}

/// Whether one of the NAL units of `packet` is a B slice. Each NAL unit
/// stands behind its length of `length_bytes` bytes. A NAL unit that the
/// packet's end cuts is read as far as it goes
fn holds_a_b_slice(packet: &[u8], length_bytes: usize) -> bool {
    let mut rest = packet;
    while let Some((length, after)) = rest.split_at_checked(length_bytes) {
        let length = (length.iter()).fold(0, |length, byte| length << 8 | usize::from(*byte));
        let (nal, after) = after.split_at(length.min(after.len()));
        if is_a_b_slice(nal) {
            return true;
        }

        rest = after;
    }

    false
}

/// Whether `nal`, a NAL unit of H.264, is a slice whose slice_type is B.
/// The slice header follows the NAL unit's header byte, with emulation
/// prevention bytes in it
fn is_a_b_slice(nal: &[u8]) -> bool {
    let Some((header, after)) = nal.split_first() else {
        return false;
    };
    if !SLICE_NAL_UNIT_TYPES.contains(&(header & 0x1F)) {
        return false;
    }

    let head = &after[..after.len().min(SLICE_HEAD_BYTES)];
    let rbsp = clear_start_code_emulation_prevention_3_byte(head);
    let mut read = BsIoSliceReader::from_slice(&rbsp);
    // first_mb_in_slice, then slice_type
    let slice_type = read.read_ue().and_then(|_| read.read_ue());

    slice_type.is_ok_and(|slice_type| B_SLICE_TYPES.contains(&slice_type))
}

/// The picture tracks of a pipe whose B pictures fail the read, and the
/// packets of each read so far
pub(super) struct BPicturesRefused {
    /// The coding of each track of the pipe whose B pictures fail the read,
    /// and the count of its packets. `None` for any other track
    tracks: Vec<Option<(PictureCoding, u64)>>,
}

impl BPicturesRefused {
    /// The tracks of the pipe whose streams are among `refused`. `entries`
    /// are the entries of the pipe's tracks, and `streams` the index of
    /// each track's stream in the file. Fails for such a track of another
    /// codec than H.264 or MPEG-4 Part 2
    pub(super) fn new(
        entries: &[TrackEntry],
        streams: &[u64],
        refused: &[u64],
    ) -> Result<BPicturesRefused, MuxError> {
        let mut tracks = Vec::with_capacity(entries.len());
        for (entry, stream) in entries.iter().zip(streams) {
            if !refused.contains(stream) {
                tracks.push(None);
                continue;
            }

            let Some(coding) = PictureCoding::of_entry(entry) else {
                return Err(MuxError::Failed(format!(
                    "ffmpeg's stream gives stream {stream} of the source in a codec whose B \
                     pictures the read does not find"
                )));
            };
            tracks.push(Some((coding, 0)));
        }

        Ok(BPicturesRefused { tracks })
    }

    /// Counts `packet`, a packet of track `place` of the pipe, which the job
    /// names `label`. Fails where the packet holds a B picture of a track
    /// whose B pictures fail the read
    pub(super) fn count(
        &mut self,
        place: usize,
        packet: &Packet<'_>,
        label: &str,
    ) -> Result<(), MuxError> {
        let Some(Some((coding, count))) = self.tracks.get_mut(place) else {
            return Ok(());
        };
        *count += 1;
        let coding = *coding;
        if !(packet.frames.iter()).any(|frame| holds_a_b_picture(coding, frame)) {
            return Ok(());
        }

        Err(MuxError::Failed(format!(
            "packet {count} of track {label} holds a B picture. An AVI's frames are timed in the \
             order they are decoded in, and a B picture is shown out of that order"
        )))
    }
}
