use std::io::{self, Seek};
use std::time::Duration;

use muxkit::{BlockAdditionMapping, Muxer, Packet, TrackEntry, TrackNumber, id};

use super::conversion::without_padding;
use super::reading::Given;
use super::sync::stretched_nanos;
use super::tap::Tap;
use super::vpx_frame_headers::VpxCodec;
use super::{MuxError, MuxedTrack};

/// The BlockAddID under which a WebM file's blocks hold ITU-T T.35
/// metadata, and the BlockAddIDType that says so in a Matroska file
pub(super) const T35_BLOCK_ADD_ID: u64 = 4;
const T35_MAPPING_TYPE: u64 = 4;

/// What the output has of a track, and what its packets are written with
pub(super) struct Written {
    /// Its number in the output
    pub(super) number: TrackNumber,
    /// The track as the job's messages name it
    pub(super) label: String,
    /// Its entry as the output has it, but for what the muxer sets itself
    pub(super) entry: TrackEntry,
    /// Whether its entry has yet to say what the BlockMores of BlockAddID 4
    /// hold. Those of a WebM file hold ITU-T T.35 metadata, HDR10+ for
    /// one, and its entries do not say so. A Matroska file's have to: a
    /// reader goes by "the BlockAddIDType that is located in the
    /// TrackEntry" (RFC 9559, 5.1.3.5.2.3), and ffmpeg passes over a
    /// BlockMore it finds no mapping for. mkvmerge adds the mapping with
    /// the first such BlockMore (`src/input/r_matroska.cpp:331-349`)
    pub(super) unmapped_t35: bool,
    /// The codec of a track of VP8 or VP9 (`vpx_codec`)
    pub(super) vpx: Option<VpxCodec>,
    pub(super) given: Given,
    pub(super) tap: Option<Tap>,
}

/// The codec of the track of `entry` where its CodecID says VP8 or VP9
pub(super) fn vpx_codec(entry: &TrackEntry) -> Option<VpxCodec> {
    let codec_id = entry.child(id::CODEC_ID).map(without_padding)?;

    [VpxCodec::Vp8, VpxCodec::Vp9]
        .into_iter()
        .find(|codec| codec.codec_id() == codec_id)
}

impl Written {
    /// `packet` with the keyframe flag that its frame's own header states,
    /// for a track of VP8 or VP9 (RFC 6386, 9.1; VP9 6.2). A source may flag
    /// a frame that is no key frame. The output then has a cue point at it,
    /// and a seek to it decodes nothing. mkvmerge goes by the header too
    /// (`src/output/p_vpx.cpp:104`). A frame whose header does not read is
    /// no key frame. A key frame refers to no other frame, so its
    /// ReferenceBlocks go. A lace stays as its source has it
    fn keyed_by_its_frame<'p>(&self, packet: &Packet<'p>) -> Packet<'p> {
        let mut packet = *packet;
        if let (Some(codec), Some(frame)) = (self.vpx, packet.frames.only()) {
            packet.keyframe = codec.frame_header(frame).keyframe;
            if packet.keyframe {
                packet.references = &[];
            }
        }

        packet
    }

    /// Writes `packet` of the track, and into the track's own file where
    /// it has one
    pub(super) fn write<W: io::Write + Seek>(
        &mut self,
        muxer: &mut Muxer<W>,
        packet: &Packet<'_>,
    ) -> Result<(), MuxError> {
        let packet = &self.keyed_by_its_frame(packet);
        if self.unmapped_t35 && packet.additions.get(T35_BLOCK_ADD_ID).is_some() {
            self.entry.add_mapping(&BlockAdditionMapping {
                id_value: Some(T35_BLOCK_ADD_ID),
                name: None,
                id_type: T35_MAPPING_TYPE,
                extra_data: Vec::new(),
            });
            muxer.replace_entry(self.number, self.entry.clone())?;
            self.unmapped_t35 = false;
        }

        // the muxer names a track by its number in the output, which no
        // message of the job goes by
        let times = muxer
            .write(self.number, packet)
            .map_err(|error| match error {
                muxkit::Error::Track { reason, .. } => {
                    MuxError::Failed(format!("track {} {reason}", self.label))
                }
                other => other.into(),
            })?;
        self.given.add(packet);
        if let Some(tap) = &mut self.tap {
            tap.write(packet, times)?;
        }

        Ok(())
    }

    /// Writes `entry`, which an encode gives `planned` late, into the room
    /// the head kept for it. A stretch lengthens what its frames last. The
    /// track's own file opens with its first entry, its frames timed by
    /// `ivf_rate` where it is an IVF file
    pub(super) fn take_entry<W: io::Write + Seek>(
        &mut self,
        muxer: &mut Muxer<W>,
        planned: &MuxedTrack,
        mut entry: TrackEntry,
        ivf_rate: Option<(u32, u32)>,
    ) -> Result<(), MuxError> {
        if let Some(sync) = planned.sync.filter(|sync| sync.stretch.is_some())
            && let Some(default) = entry.default_duration()
        {
            let nanos = i128::try_from(default.as_nanos()).unwrap_or(i128::MAX);
            let stretched = u64::try_from(stretched_nanos(sync, nanos)).ok();
            entry.set_default_duration(stretched.map(Duration::from_nanos));
        }
        muxer
            .replace_entry(self.number, entry.clone())
            .map_err(|error| match error {
                muxkit::Error::Format(why) => {
                    MuxError::Failed(format!("track {}: {why}", self.label))
                }
                other => other.into(),
            })?;
        if let (None, Some(path)) = (&self.tap, &planned.tap) {
            self.tap = Some(Tap::open_encoded(path, &planned.label, &entry, ivf_rate)?);
        }
        self.vpx = vpx_codec(&entry);
        self.entry = entry;

        Ok(())
    }
}
