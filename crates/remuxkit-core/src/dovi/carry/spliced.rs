use std::collections::VecDeque;

use muxkit::{Frame, FrameBuf};

use super::super::matroska::{Record, hvcc_with_sps_colour, units};
use super::super::obu::{self, SequenceHeader};
use super::super::writer::FrameWriter;
use super::super::{Failure, ObuBuf};
use super::{
    Carry, Carrying, FrameMetadata, SourceTimeCount, UnitPatch, failed, nearest_millis, write_unit,
};
use crate::gpu_stream::GpuStreamPatch;
use crate::spec::VideoCodec;

/// A frame an encode returned, with the metadata of its source frame
/// written into it
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CarriedFrame<B> {
    /// The time of its source frame, in nanoseconds
    pub(crate) source_time: u64,
    pub(crate) frame: FrameBuf,
    /// What the copy gave with the returned frame
    pub(crate) block: B,
}

/// Why a returned frame cannot be read before its track's CodecPrivate
const NO_ENCODED_CODEC_PRIVATE: &str =
    "an encoded frame came before its track's codec private data";

/// The writer of the carried frames of an encoded track, by the track's
/// codec
enum CarriedFrameWriter {
    Hevc {
        /// Bytes in front of every NAL unit of an encoded frame
        length_size: usize,
        writer: FrameWriter,
    },
    Av1 {
        /// The sequence header in force before the next encoded frame
        sequence: SequenceHeader,
    },
}

impl CarriedFrameWriter {
    /// `frame`, which the encode returned at `time` milliseconds, with the
    /// metadata `carrying` holds for it. Returns the time of its source
    /// frame in nanoseconds too
    fn carried(
        &mut self,
        carrying: &mut Carrying,
        time: u64,
        frame: Frame,
    ) -> Result<(FrameBuf, u64), Failure> {
        match self {
            CarriedFrameWriter::Hevc {
                length_size,
                writer,
            } => {
                let nals = units(frame, *length_size);
                let source_time = carrying.encoded_hevc_frame(time, &nals, writer)?;
                let Some((_, with_metadata)) = writer.take().next() else {
                    return Err(failed("the carry wrote no frame for an encoded frame"));
                };

                Ok((with_metadata, source_time))
            }
            CarriedFrameWriter::Av1 { sequence } => {
                carrying.encoded_av1_unit(time, frame, sequence)
            }
        }
    }
}

/// How a source frame reaches the carry, by the source track's codec
enum SourceFrameReader {
    /// An HEVC frame is split into its NAL units
    Hevc {
        /// Bytes in front of every NAL unit of a source frame
        length_size: usize,
    },
    /// An AV1 frame is one temporal unit, which goes on whole
    Av1 {
        /// The sequence header in force before the next source frame
        sequence: SequenceHeader,
    },
}

/// A returned frame that waits for the metadata of its source frame
struct WaitingFrame<B> {
    /// Its time in milliseconds
    time: u64,
    frame: FrameBuf,
    block: B,
}

/// The carry of one track inside the mux or a Matroska copy. Either gives
/// it each frame the track's encode is fed, and each frame the encode
/// returns. It gives back each returned frame with the metadata and the
/// time of its source frame.
///
/// A pass that writes a metadata file into HEVC source frames knows a
/// frame's metadata once the next keyframe has come. A frame the encode
/// returns before that waits here. An AV1 source frame is its own display
/// frame, so its metadata is known as it comes. The frames leave in the
/// order the encode returned them
pub(crate) struct SplicedCarry<B> {
    carrying: Carrying,
    /// The codec of the source track
    source_codec: VideoCodec,
    /// The reader of the source frames. `None` until the source track's
    /// CodecPrivate is given
    source: Option<SourceFrameReader>,
    /// The codec of the encoded track
    codec: VideoCodec,
    /// The writer of the carried frames. `None` until the encoded track's
    /// CodecPrivate is given
    encoded: Option<CarriedFrameWriter>,
    waiting: VecDeque<WaitingFrame<B>>,
}

impl<B> SplicedCarry<B> {
    /// Starts `carry`. The metadata files it writes into the frames are
    /// read here, before the copy creates its output
    pub(crate) fn begin(carry: &Carry) -> Result<SplicedCarry<B>, Failure> {
        Ok(SplicedCarry {
            carrying: Carrying::begin(carry, SourceTimeCount::Matroska)?,
            source_codec: carry.source_codec,
            source: None,
            codec: carry.codec,
            encoded: None,
            waiting: VecDeque::new(),
        })
    }

    /// Whether the source track's CodecPrivate has been given
    pub(crate) fn has_source_codec_private(&self) -> bool {
        self.source.is_some()
    }

    /// Takes `codec_private`, the CodecPrivate of the source track. An hvcC
    /// says how a source frame is split into NAL units. An av1C holds the
    /// sequence header in force at the first frame. Its RPU and HDR10+, a
    /// copy of the first frame's, are not read
    pub(crate) fn source_codec_private(&mut self, codec_private: &[u8]) -> Result<(), Failure> {
        let reader = match self.source_codec {
            VideoCodec::Hevc => SourceFrameReader::Hevc {
                length_size: Record::parse(codec_private)?.length_size,
            },
            VideoCodec::Av1 => SourceFrameReader::Av1 {
                sequence: SequenceHeader::in_source_av1c(codec_private).map_err(Failure::Stream)?,
            },
        };
        self.source = Some(reader);

        Ok(())
    }

    /// Takes `codec_private`, the CodecPrivate of the encoded track. An
    /// hvcC says how an encoded frame is split into NAL units. Returns it
    /// with the SPS colour written into it, and `None` when the carry has
    /// no SPS colour. An av1C holds the sequence header in force at the
    /// first frame. It is kept as it is, and `None` is returned. An av1C
    /// that holds an RPU or HDR10+ fails
    pub(crate) fn encoded_codec_private(
        &mut self,
        codec_private: &[u8],
    ) -> Result<Option<Vec<u8>>, Failure> {
        let (encoded, patched) = match self.codec {
            VideoCodec::Hevc => {
                let (length_size, writer) = encoded_frames(codec_private)?;
                let patch = self.carrying.unit_patch.as_ref();
                let patched = patched_codec_private(codec_private, patch)?;
                let encoded = CarriedFrameWriter::Hevc {
                    length_size,
                    writer,
                };
                (encoded, patched)
            }
            VideoCodec::Av1 => {
                let sequence =
                    SequenceHeader::in_encoded_av1c(codec_private).map_err(Failure::Stream)?;
                (CarriedFrameWriter::Av1 { sequence }, None)
            }
        };
        self.encoded = Some(encoded);

        Ok(patched)
    }

    /// The next frame of the source track in stream order, at `time`
    /// nanoseconds
    pub(crate) fn source_frame(&mut self, time: u64, frame: Frame) -> Result<(), Failure> {
        match &mut self.source {
            Some(SourceFrameReader::Hevc { length_size }) => {
                let nals = units(frame, *length_size);
                self.carrying.source_hevc_frame(time, &nals)
            }
            Some(SourceFrameReader::Av1 { sequence }) => {
                self.carrying.source_av1_unit(time, frame, sequence)
            }
            None => Err(failed(
                "a source frame came before its track's codec private data",
            )),
        }
    }

    /// The source track has no more frames. The metadata of every source
    /// frame is known from here on
    pub(crate) fn end_source(&mut self) -> Result<(), Failure> {
        self.carrying.end_source()
    }

    /// Whether a frame at `time` nanoseconds can be given to
    /// `returned_frame`: its source frame has come, or the source has ended
    pub(crate) fn has_source_frame_at(&self, time: u64) -> bool {
        self.carrying.has_source_frame_at(nearest_millis(time))
    }

    /// Whether a returned frame waits for the metadata of its source frame
    pub(crate) fn holds_a_frame(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// Takes `frame`, which the encode returned at `time` nanoseconds.
    /// `block` comes back with the frame once it is carried
    pub(crate) fn returned_frame(&mut self, time: u64, frame: FrameBuf, block: B) {
        self.waiting.push_back(WaitingFrame {
            time: nearest_millis(time),
            frame,
            block,
        });
    }

    /// The returned frames whose source frames' metadata is known by now,
    /// each with that metadata written into it. They come in the order
    /// the encode returned them, and stop at the first frame that still
    /// waits
    pub(crate) fn take_carried(&mut self) -> Result<Vec<CarriedFrame<B>>, Failure> {
        let mut carried = Vec::new();
        while let Some(WaitingFrame { time, frame, block }) =
            (self.waiting).pop_front_if(|next| self.carrying.can_take_encoded_frame_at(next.time))
        {
            let Some(encoded) = &mut self.encoded else {
                return Err(failed(NO_ENCODED_CODEC_PRIVATE));
            };

            let (with_metadata, source_time) = encoded.carried(&mut self.carrying, time, &frame)?;
            carried.push(CarriedFrame {
                source_time,
                frame: with_metadata,
                block,
            });
        }

        Ok(carried)
    }

    /// Ends the carry, and writes its metadata files. Returns its
    /// warnings. A returned frame that still waits fails the carry
    pub(crate) fn finish(self) -> Result<Vec<String>, Failure> {
        if !self.waiting.is_empty() {
            return Err(failed(
                "the carry ended with encoded frames that still wait for their metadata",
            ));
        }

        Ok(self.carrying.finish()?.warnings)
    }
}

/// The writing of a patch into one encoded track inside a Matroska copy.
/// The track's encode carries nothing dynamic. Each frame the encode
/// returns is rewritten as it comes
pub(crate) struct SplicedGpuStreamPatch {
    frames: PatchedFrames,
}

/// How a patch goes into the frames of an encoded track, by the track's
/// codec
enum PatchedFrames {
    Hevc {
        patch: UnitPatch,
        /// Bytes in front of every NAL unit of an encoded frame, and the
        /// writer of the rewritten frames. `None` until the encoded track's
        /// CodecPrivate is given
        encoded: Option<(usize, FrameWriter)>,
        /// The next returned frame's number in decode order. Frame 0 takes
        /// the static values whatever its type
        rewritten: u64,
    },
    Av1 {
        /// The metadata OBUs of the patch's static HDR10 values. `None`
        /// leaves the encoder's own
        static_hdr10: Option<Vec<ObuBuf>>,
    },
}

impl SplicedGpuStreamPatch {
    /// The writing of `patch` into an encoded track of `codec`
    pub(crate) fn new(patch: GpuStreamPatch, codec: VideoCodec) -> SplicedGpuStreamPatch {
        let frames = match codec {
            VideoCodec::Hevc => PatchedFrames::Hevc {
                patch: UnitPatch::of(patch),
                encoded: None,
                rewritten: 0,
            },
            VideoCodec::Av1 => PatchedFrames::Av1 {
                static_hdr10: patch.static_hdr10.map(obu::static_hdr10_obus),
            },
        };

        SplicedGpuStreamPatch { frames }
    }

    /// Takes `codec_private`, the CodecPrivate of the encoded track. An
    /// hvcC says how an encoded frame is split into NAL units. Returns it
    /// with the SPS colour written into it, and `None` when the patch has
    /// no SPS colour. An av1C is kept as it is, and `None` is returned
    pub(crate) fn encoded_codec_private(
        &mut self,
        codec_private: &[u8],
    ) -> Result<Option<Vec<u8>>, Failure> {
        match &mut self.frames {
            PatchedFrames::Hevc { patch, encoded, .. } => {
                *encoded = Some(encoded_frames(codec_private)?);

                patched_codec_private(codec_private, Some(&*patch))
            }
            PatchedFrames::Av1 { .. } => Ok(None),
        }
    }

    /// `frame`, the next frame the encode returned, with the patch written
    /// into it
    pub(crate) fn rewrite(&mut self, frame: Frame) -> Result<FrameBuf, Failure> {
        match &mut self.frames {
            PatchedFrames::Hevc {
                patch,
                encoded,
                rewritten,
            } => {
                let Some((length_size, frames)) = encoded else {
                    return Err(failed(NO_ENCODED_CODEC_PRIVATE));
                };

                let nals = units(frame, *length_size);
                write_unit(
                    frames,
                    *rewritten,
                    &nals,
                    &FrameMetadata::default(),
                    Some(&*patch),
                )?;
                *rewritten += 1;
                let Some((_, written)) = frames.take().next() else {
                    return Err(failed("the pass wrote no frame for an encoded frame"));
                };

                Ok(written)
            }
            PatchedFrames::Av1 {
                static_hdr10: Some(written),
            } => obu::with_static_hdr10_obus(frame, written).map_err(Failure::Stream),
            PatchedFrames::Av1 { static_hdr10: None } => Ok(frame.to_vec()),
        }
    }
}

/// `hvcc` with the SPS colour of `patch` written into it. `None` when the
/// patch has no SPS colour
fn patched_codec_private(
    hvcc: &[u8],
    patch: Option<&UnitPatch>,
) -> Result<Option<Vec<u8>>, Failure> {
    let colour = patch.and_then(|patch| patch.sps_colour);

    colour
        .map(|colour| hvcc_with_sps_colour(hvcc, colour))
        .transpose()
}

/// The length size that `hvcc`, an encoded track's CodecPrivate, names for
/// its frames' NAL units, and a writer of frames of that length size
fn encoded_frames(hvcc: &[u8]) -> Result<(usize, FrameWriter), Failure> {
    let length_size = Record::parse(hvcc)?.length_size;

    Ok((length_size, FrameWriter::of_access_units(length_size)))
}
