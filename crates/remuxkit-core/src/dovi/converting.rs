use muxkit::{Frame, FrameBuf};

use super::convert::{Pass, Summary};
use super::display_order::{Timestamps, is_irap};
use super::inject::Injection;
use super::matroska::{Record, units};
use super::obu::SequenceHeader;
use super::writer::FrameWriter;
use super::{Conversion, Failure};
use crate::spec::VideoCodec;

/// A converted track's pass, which takes the track's frames one by one as
/// a Matroska writer reads them, and gives each back in the track's layout
pub(crate) struct Converting {
    pass: Pass<FrameWriter>,
    reading: BlockReading,
}

/// How the frames of a converted track reach its pass
enum BlockReading {
    /// Each frame is an HEVC access unit. Each NAL unit in it follows its
    /// length, in `length_size` bytes. `timestamps` gives each unit its
    /// display place
    Hevc {
        timestamps: Timestamps,
        length_size: usize,
    },
    /// Each frame is an AV1 temporal unit, which shows one frame.
    /// `sequence` is the sequence header in force
    Av1 { sequence: SequenceHeader },
}

impl Converting {
    /// The pass of `conversion` over the track whose entry states
    /// `codec_id` and `codec_private`. They say how its frames are read. A
    /// track of any codec but AV1 is read as HEVC. `injection` holds the
    /// metadata files the pass writes. A message names the track `track`
    pub(crate) fn begin(
        conversion: &Conversion,
        injection: Option<Injection>,
        track: &str,
        codec_id: Option<&[u8]>,
        codec_private: Option<&[u8]>,
    ) -> Result<Converting, Failure> {
        let codec_private = codec_private
            .ok_or_else(|| Failure::Stream(format!("track {track} has no codec private data")))?;
        let av1 = codec_id == Some(VideoCodec::Av1.codec_id().as_bytes());
        let (frames, reading) = match av1 {
            true => {
                let sequence =
                    SequenceHeader::in_source_av1c(codec_private).map_err(Failure::Stream)?;
                let reading = BlockReading::Av1 { sequence };
                (FrameWriter::of_temporal_units(), reading)
            }
            false => {
                let length_size = Record::parse(codec_private)?.length_size;
                let reading = BlockReading::Hevc {
                    timestamps: Timestamps::default(),
                    length_size,
                };
                (FrameWriter::of_access_units(length_size), reading)
            }
        };

        Ok(Converting {
            pass: conversion.pass(frames, injection),
            reading,
        })
    }

    /// Whether the pass gives a frame back later than it takes it. An HEVC
    /// pass that writes metadata files holds each access unit until it
    /// knows the unit's place in display order. It knows the places of the
    /// units it holds at the next IRAP access unit. It also knows them once
    /// it has taken as many frames as the files hold entries for. A track
    /// of fewer frames than that has its last units given back when the
    /// pass ends. Every other pass gives each frame back as it takes it
    pub(crate) fn holds_frames(&self) -> bool {
        matches!(self.reading, BlockReading::Hevc { .. }) && self.pass.takes_metadata_files()
    }

    /// Whether the pass writes metadata files into the frames, each entry
    /// into the frame of its place
    pub(crate) fn takes_metadata_files(&self) -> bool {
        self.pass.takes_metadata_files()
    }

    /// Frame `decoded` of the track, counted from 0 in the order of the
    /// track's blocks. `timestamp` is the frame's time, counted in any unit.
    /// An HEVC frame past the last one the metadata files hold an entry for
    /// fails
    pub(crate) fn frame(
        &mut self,
        decoded: u64,
        timestamp: u64,
        frame: Frame,
    ) -> Result<(), Failure> {
        match &mut self.reading {
            BlockReading::Av1 { sequence } => self.pass.temporal_unit(decoded, frame, sequence),
            BlockReading::Hevc {
                timestamps,
                length_size,
            } => {
                let injection = self.pass.injection();
                let entries = injection.map(Injection::frames_with_entries);
                if let Some(injection) = injection
                    && entries.is_some_and(|entries| decoded >= entries)
                {
                    return Err(injection.frame_without_entry());
                }

                // a converted frame is about as long as its source frame
                self.pass.writer().reserve_frame(decoded, frame.len());
                let nals = units(frame, *length_size);
                self.pass
                    .placed(timestamps.push(timestamp, is_irap(&nals)))?;
                self.pass.begin_unit(decoded)?;
                for nal in nals {
                    self.pass.nal(nal)?;
                }
                self.pass.end_unit()?;

                // no frame of the track comes after the last one the files
                // hold an entry for, so the units held have their places
                if entries == Some(decoded + 1) {
                    self.pass.placed(timestamps.finish())?;
                }

                Ok(())
            }
        }
    }

    /// The frames the pass has written since the last call, in decode
    /// order, each with its decode number
    pub(crate) fn take(&mut self) -> impl Iterator<Item = (u64, FrameBuf)> + '_ {
        self.pass.writer().take()
    }

    /// Takes back `frame`, a frame `take` gave that is written. A later
    /// frame takes its room
    pub(crate) fn give_back(&mut self, frame: FrameBuf) {
        self.pass.writer().give_back(frame);
    }

    /// Ends the pass. Returns what it counted, and the frames it still held
    pub(crate) fn finish(mut self) -> Result<(Summary, FrameWriter), Failure> {
        if let BlockReading::Hevc { timestamps, .. } = &mut self.reading {
            self.pass.placed(timestamps.finish())?;
        }

        self.pass.finish()
    }
}
