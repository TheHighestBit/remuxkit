use std::collections::BTreeMap;

use super::frame_run::Picture;
use super::hevc_stream::frame_lasts;
use super::hevc_syntax::{
    BLA_N_LP, BLA_W_LP, CRA_NUT, EOB_NUT, EOS_NUT, FD_NUT, HEADER_BYTES, IDR_N_LP, IDR_W_RADL,
    PPS_NUT, PREFIX_SEI_NUT, PpsFacts, RADL_N, RADL_R, RASL_N, RASL_R, RSV_NVCL45, RSV_NVCL47,
    SPS_NUT, SUFFIX_SEI_NUT, SliceHead, SliceUnread, SpsFacts, UNSPEC56, UNSPEC61, UNSPEC62,
    UNSPEC63, UUID_BYTES, VPS_NUT, is_irap, is_sub_layer_non_reference, layer_id, pps_facts,
    slice_head, sps_facts, temporal_id, unit_type, user_data_unregistered, vps_id,
};
use super::nal_stream::{AccessUnitRules, UnitPlace};
use crate::dovi::{Nal, NalBuf, PayloadBuf, is_unread_rpu, rpu_info};

/// The parameter sets of one layer of a stream: the latest of each id, in
/// the order the ids first came in
#[derive(Debug, Default)]
pub(super) struct ParameterSets {
    pub(super) video: Vec<(u64, NalBuf)>,
    pub(super) sequence: Vec<(NalBuf, SpsFacts)>,
    pub(super) picture: Vec<(NalBuf, PpsFacts)>,
}

impl ParameterSets {
    /// Keeps `nal`, a VPS, an SPS or a PPS, in place of one of its id.
    /// `None` for one that does not read
    fn keep(&mut self, nal: Nal) -> Option<()> {
        match unit_type(nal) {
            VPS_NUT => {
                let id = vps_id(nal)?;
                let set = (id, nal.to_vec());
                match self.video.iter_mut().find(|(of, _)| *of == id) {
                    Some(kept) => *kept = set,
                    None => self.video.push(set),
                }
            }
            SPS_NUT => {
                let facts = sps_facts(nal)?;
                let id = facts.id;
                let set = (nal.to_vec(), facts);
                match self.sequence.iter_mut().find(|(_, of)| of.id == id) {
                    Some(kept) => *kept = set,
                    None => self.sequence.push(set),
                }
            }
            PPS_NUT => {
                let facts = pps_facts(nal)?;
                let id = facts.id;
                let set = (nal.to_vec(), facts);
                match self.picture.iter_mut().find(|(_, of)| of.id == id) {
                    Some(kept) => *kept = set,
                    None => self.picture.push(set),
                }
            }
            _ => {}
        }

        Some(())
    }

    /// The PPS of `id`, with the SPS it names
    fn of_pps(&self, id: u64) -> Option<(&PpsFacts, &SpsFacts)> {
        let (_, pps) = self.picture.iter().find(|(_, pps)| pps.id == id)?;
        let (_, sps) = self.sequence.iter().find(|(_, sps)| sps.id == pps.sps_id)?;

        Some((pps, sps))
    }

    /// Each VPS, then each SPS, then each PPS, each behind a length of four
    /// bytes
    fn with_lengths(&self) -> Vec<u8> {
        let videos = self.video.iter().map(|(_, nal)| nal);
        let sequences = self.sequence.iter().map(|(nal, _)| nal);
        let pictures = self.picture.iter().map(|(nal, _)| nal);
        let mut out = Vec::new();
        for nal in videos.chain(sequences).chain(pictures) {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }

        out
    }
}

/// The messages of user data unregistered of a layer: the payload of the
/// first message of each UUID, by its UUID
type UserData = BTreeMap<[u8; UUID_BYTES], PayloadBuf>;

/// The rules of ITU-T H.265 for the units of a bare HEVC stream, as
/// mkvmerge's HEVC reader takes them (`src/common/hevc/es_parser.cpp`).
///
/// An access unit starts at an AUD, a VPS, an SPS, a PPS, a prefix SEI or
/// another unit that comes ahead of a picture, and at the first slice of a
/// picture, where a picture came since the access unit being read started.
/// Filler data and an end of bitstream are left out [measured: mkvmerge
/// leaves them out, and keeps an end of sequence]. The frames of each
/// picture that is kept last as long as those of the first keyframe.
///
/// The rules also gather what the track's entry is made of: the stream's
/// parameter sets, its messages of user data unregistered until its second
/// keyframe, and the Dolby Vision profile of its first RPU that reads. Of a
/// Dolby Vision enhancement layer in units of type 63 they gather the sets
/// and the messages too
#[derive(Debug, Default)]
pub(super) struct HevcAccessUnits {
    pub(super) sets: ParameterSets,
    /// The SPS that the first keyframe's first slice names through its PPS.
    /// It describes the stream
    pub(super) first_keyframe_sps: Option<SpsFacts>,
    /// The nanoseconds a frame of the first keyframe lasts
    first_keyframe_frame_nanos: u64,
    pub(super) user_data: UserData,
    /// The parameter sets of the Dolby Vision enhancement layer
    pub(super) layer_sets: ParameterSets,
    pub(super) layer_user_data: UserData,
    /// The Dolby Vision profile of the first RPU that reads
    pub(super) rpu_profile: Option<u8>,
    /// Whether a picture came since the access unit being read started
    pictured: bool,
    /// Whether a VPS, an SPS or a PPS came since the access unit being read
    /// started
    has_sets: bool,
    /// The slice_pic_order_cnt_lsb and the PicOrderCntMsb of the picture
    /// that the next picture's count follows from: prevTid0Pic (H.265
    /// 8.3.1)
    previous: (i64, i64),
    /// Whether an end of sequence or of bitstream came since the last
    /// picture
    sequence_ended: bool,
    /// The keyframes kept so far
    keyframes: u64,
    /// Whether the RASL pictures read are those of the first keyframe, a
    /// CRA picture. They refer to pictures ahead of it, which the output
    /// does not hold
    leading_left_out: bool,
}

impl HevcAccessUnits {
    /// Whether the rules gather what the entry is made of. The entry is
    /// made once the first run is read, and nothing after the second
    /// keyframe reaches it
    fn gathering(&self) -> bool {
        self.keyframes < 2
    }

    /// Starts an access unit at a unit that comes ahead of a picture, where
    /// a picture came since the one being read started. Returns whether it
    /// does
    fn ahead_of_a_picture(&mut self) -> bool {
        let starts = self.pictured;
        if starts {
            self.pictured = false;
            self.has_sets = false;
        }

        starts
    }

    /// What a unit of a slice of `kind` is to the access units
    fn slice(&mut self, nal: Nal, kind: u8) -> Result<UnitPlace, String> {
        let layer = layer_id(nal);
        if layer > 0 {
            return Err(format!(
                "is a slice of layer {layer}, and the track holds pictures of one layer"
            ));
        }
        let Some(&flags) = nal.get(HEADER_BYTES) else {
            return Ok(UnitPlace::Unread);
        };
        // first_slice_segment_in_pic_flag
        if flags & 0x80 == 0 {
            return Ok(UnitPlace::Joins(None));
        }

        let starts = self.ahead_of_a_picture();
        self.pictured = true;
        let head = slice_head(nal, |id| self.sets.of_pps(id));
        // the bits of the count, whether the stream has one sub-layer, and
        // the nanoseconds a frame lasts
        let of_its_sps = |head: &SliceHead| {
            let (_, sps) = self.sets.of_pps(head.pps_id)?;
            let one_sub_layer = sps.max_sub_layers_minus1 == 0;
            Some((sps.order_count_bits, one_sub_layer, frame_lasts(sps)))
        };
        let picture = match head {
            Ok(head) => match of_its_sps(&head) {
                Some(sps) => self.picture(nal, kind, head, sps)?,
                None => return Ok(UnitPlace::Unread),
            },
            Err(SliceUnread::Unreadable) => return Ok(UnitPlace::Unread),
            // a picture ahead of the first keyframe may lack its sets
            Err(SliceUnread::UnknownPps(_)) if self.keyframes == 0 => Picture {
                order: 0,
                keyframe: false,
                discardable: false,
                left_out: true,
                ahead: Vec::new(),
            },
            Err(SliceUnread::UnknownPps(id)) => {
                return Err(format!(
                    "is a slice that names PPS {id}, which the stream has not given"
                ));
            }
        };

        Ok(match starts {
            true => UnitPlace::Starts(Some(picture)),
            false => UnitPlace::Joins(Some(picture)),
        })
    }

    /// The picture of `nal`, the first slice of a picture of `kind`, whose
    /// head is `head`. Its SPS gives the bits of the picture order count's
    /// low part, says whether the stream has one sub-layer, and gives the
    /// nanoseconds a frame lasts. Fails for a picture that is kept whose
    /// frame lasts another time than the first keyframe's, since the
    /// stream's frames lie one spacing apart
    fn picture(
        &mut self,
        nal: Nal,
        kind: u8,
        head: SliceHead,
        (order_count_bits, one_sub_layer, frame_nanos): (u32, bool, u64),
    ) -> Result<Picture, String> {
        let lsb = head.order_count_lsb;
        let idr = matches!(kind, IDR_W_RADL | IDR_N_LP);
        let bla = (BLA_W_LP..=BLA_N_LP).contains(&kind);
        let irap = is_irap(kind);
        let keyframe = irap && head.intra;

        // the picture order count (H.265 8.3.1). An IRAP picture that is the
        // output's first, or that follows an end of sequence, starts a coded
        // video sequence, as an IDR and a BLA picture always do. The high
        // part of its count is 0
        let starts_a_sequence = idr || bla || self.keyframes == 0 || self.sequence_ended;
        let msb = match irap && starts_a_sequence {
            true => 0,
            false => {
                let max = 1 << order_count_bits;
                let (previous_lsb, previous_msb) = self.previous;
                if lsb < previous_lsb && previous_lsb - lsb >= max / 2 {
                    previous_msb + max
                } else if lsb > previous_lsb && lsb - previous_lsb > max / 2 {
                    previous_msb - max
                } else {
                    previous_msb
                }
            }
        };
        let leading = matches!(kind, RADL_N | RADL_R | RASL_N | RASL_R);
        let tid0 = temporal_id(nal) == Some(0);
        if tid0 && !leading && !is_sub_layer_non_reference(kind) {
            self.previous = (lsb, msb);
        }
        self.sequence_ended = false;

        let left_out = match keyframe {
            true => false,
            false if self.keyframes == 0 => true,
            false => self.leading_left_out && matches!(kind, RASL_N | RASL_R),
        };
        if irap {
            self.leading_left_out = keyframe && self.keyframes == 0 && kind == CRA_NUT;
        }
        // a keyframe without a parameter set of its own gets the stream's
        // ahead of its access unit, as mkvmerge writes it [measured]. They
        // go ahead of its delimiter too
        let ahead = match keyframe && !self.has_sets {
            true => self.sets.with_lengths(),
            false => Vec::new(),
        };
        if keyframe && self.keyframes == 0 {
            let of_its_pps = self.sets.of_pps(head.pps_id);
            self.first_keyframe_sps = of_its_pps.map(|(_, sps)| sps.clone());
            self.first_keyframe_frame_nanos = frame_nanos;
        }
        if !left_out && frame_nanos != self.first_keyframe_frame_nanos {
            return Err(
                "is a slice that names an SPS whose frames last another time than those of the \
                 stream's first keyframe, which remuxkit's framer does not read"
                    .to_owned(),
            );
        }
        self.keyframes += u64::from(keyframe);

        Ok(Picture {
            order: msb + lsb,
            keyframe,
            discardable: is_sub_layer_non_reference(kind) && one_sub_layer,
            left_out,
            ahead,
        })
    }

    /// Gathers the parameter sets and the messages of user data
    /// unregistered of the enhancement layer unit in `nal`, a unit of type
    /// 63 that wraps it behind a header of its own
    fn gather_the_layer(&mut self, nal: Nal) {
        let Some(inner) = nal
            .get(HEADER_BYTES..)
            .filter(|inner| inner.len() >= HEADER_BYTES)
        else {
            return;
        };
        match unit_type(inner) {
            VPS_NUT | SPS_NUT | PPS_NUT => {
                // one that does not read stays out of the layer's record
                let _ = self.layer_sets.keep(inner);
            }
            PREFIX_SEI_NUT => gather_user_data(&mut self.layer_user_data, inner),
            _ => {}
        }
    }

    /// Reads `rpu`, a unit of type 62, until an RPU reads. The first RPU
    /// that reads while the rules gather what the entry is made of gives
    /// the Dolby Vision profile. An RPU that reads once the entry is made
    /// without a profile fails. The output would lose its Dolby Vision
    fn read_the_rpu(&mut self, rpu: Nal) -> Result<(), String> {
        if self.rpu_profile.is_some() {
            return Ok(());
        }

        let profile = rpu_info(rpu).map(|info| info.profile);
        if self.gathering() {
            self.rpu_profile = profile;
            return Ok(());
        }
        if profile.is_none() {
            return Ok(());
        }

        Err(
            "is a Dolby Vision RPU, and the stream's frames up to its second keyframe hold no \
             RPU that reads. The output would lose its Dolby Vision"
                .to_owned(),
        )
    }
}

impl AccessUnitRules for HevcAccessUnits {
    fn place(&mut self, nal: Nal) -> Result<UnitPlace, String> {
        if nal.len() < HEADER_BYTES {
            return Ok(UnitPlace::Unread);
        }

        let kind = unit_type(nal);
        match kind {
            FD_NUT => Ok(UnitPlace::LeftOut),
            EOB_NUT => {
                self.sequence_ended = true;
                Ok(UnitPlace::LeftOut)
            }
            EOS_NUT => {
                self.sequence_ended = true;
                Ok(UnitPlace::Joins(None))
            }
            0..=9 | BLA_W_LP..=CRA_NUT => self.slice(nal, kind),
            UNSPEC62 => {
                self.read_the_rpu(nal)?;
                Ok(UnitPlace::Joins(None))
            }
            SUFFIX_SEI_NUT | RSV_NVCL45..=RSV_NVCL47 | UNSPEC56..=UNSPEC61 => {
                Ok(UnitPlace::Joins(None))
            }
            UNSPEC63 => {
                if self.gathering() {
                    self.gather_the_layer(nal);
                }
                Ok(UnitPlace::Joins(None))
            }
            // an AUD, a parameter set, a prefix SEI, and the units that
            // mkvmerge takes for such: the reserved and unspecified types
            // of a unit ahead of a picture, and the reserved types of slices
            _ => {
                let starts = self.ahead_of_a_picture();
                let read = match kind {
                    VPS_NUT | SPS_NUT | PPS_NUT if layer_id(nal) == 0 => {
                        self.has_sets = true;
                        self.sets.keep(nal)
                    }
                    PREFIX_SEI_NUT if self.gathering() => {
                        gather_user_data(&mut self.user_data, nal);
                        Some(())
                    }
                    _ => Some(()),
                };

                Ok(match (read, starts) {
                    (None, _) => UnitPlace::Unread,
                    (Some(()), true) => UnitPlace::Starts(None),
                    (Some(()), false) => UnitPlace::Joins(None),
                })
            }
        }
    }

    /// An RPU that does not read. It joins the access unit of its picture
    fn is_cut_by_the_streams_end(&self, nal: Nal) -> bool {
        is_unread_rpu(nal)
    }
}

/// Keeps the payload of each message of user data unregistered in `sei`,
/// a prefix SEI, whose UUID `user_data` holds none of
fn gather_user_data(user_data: &mut UserData, sei: Nal) {
    for payload in user_data_unregistered(sei) {
        if let Some(uuid) = payload.first_chunk::<UUID_BYTES>() {
            user_data.entry(*uuid).or_insert(payload);
        }
    }
}
