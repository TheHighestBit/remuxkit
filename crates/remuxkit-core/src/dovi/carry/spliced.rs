use std::collections::VecDeque;

use super::super::Failure;
use super::super::matroska::{Record, units};
use super::super::writer::FrameWriter;
use super::{Carry, Carrying, failed, nearest_millis};
use crate::matroska::{Frame, FrameBuf};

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

/// A returned frame that waits for the metadata of its source frame
struct WaitingFrame<B> {
    /// Its time in milliseconds
    time: u64,
    frame: FrameBuf,
    block: B,
}

/// The carry of one track inside a Matroska copy. The copy gives it each
/// frame the track's encode is fed, and each frame the encode returns. It
/// gives back each returned frame with the metadata and the time of its
/// source frame.
///
/// A pass that writes a metadata file into the frames knows a frame's
/// metadata once the next keyframe has come. A frame the encode returns
/// before that waits here. The frames leave in the order the encode
/// returned them
pub(crate) struct SplicedCarry<B> {
    carrying: Carrying,
    /// Bytes in front of every NAL unit of a source frame. `None` until
    /// the source track's CodecPrivate is given
    source_length_size: Option<usize>,
    /// Bytes in front of every NAL unit of an encoded frame, and the
    /// writer of the carried frames. `None` until the encoded track's
    /// CodecPrivate is given
    encoded: Option<(usize, FrameWriter)>,
    waiting: VecDeque<WaitingFrame<B>>,
}

impl<B> SplicedCarry<B> {
    /// Starts `carry`. The metadata files it writes into the frames are
    /// read here, before the copy creates its output
    pub(crate) fn begin(carry: &Carry) -> Result<SplicedCarry<B>, Failure> {
        Ok(SplicedCarry {
            carrying: Carrying::begin(carry)?,
            source_length_size: None,
            encoded: None,
            waiting: VecDeque::new(),
        })
    }

    /// Whether the source track's CodecPrivate has been given
    pub(crate) fn has_source_codec_private(&self) -> bool {
        self.source_length_size.is_some()
    }

    /// Takes `hvcc`, the CodecPrivate of the source track. It says how a
    /// source frame is split into NAL units
    pub(crate) fn source_codec_private(&mut self, hvcc: &[u8]) -> Result<(), Failure> {
        self.source_length_size = Some(Record::parse(hvcc)?.length_size);

        Ok(())
    }

    /// Takes `hvcc`, the CodecPrivate of the encoded track. It says how an
    /// encoded frame is split into NAL units
    pub(crate) fn encoded_codec_private(&mut self, hvcc: &[u8]) -> Result<(), Failure> {
        let length_size = Record::parse(hvcc)?.length_size;
        self.encoded = Some((length_size, FrameWriter::new(length_size)));

        Ok(())
    }

    /// The next frame of the source track in stream order, at `time`
    /// nanoseconds
    pub(crate) fn source_frame(&mut self, time: u64, frame: Frame) -> Result<(), Failure> {
        let Some(length_size) = self.source_length_size else {
            return Err(failed(
                "a source frame came before its track's codec private data",
            ));
        };

        self.carrying.source_frame(time, &units(frame, length_size))
    }

    /// The source track has no more frames. The metadata of every source
    /// frame is known from here on
    pub(crate) fn end_source(&mut self) -> Result<(), Failure> {
        self.carrying.end_source()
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
            let Some((length_size, frames)) = &mut self.encoded else {
                return Err(failed(
                    "an encoded frame came before its track's codec private data",
                ));
            };

            let nals = units(&frame, *length_size);
            let source_time = self.carrying.encoded_frame(time, &nals, frames)?;
            let Some((_, with_metadata)) = frames.take().next() else {
                return Err(failed("the carry wrote no frame for an encoded frame"));
            };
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
