use std::path::Path;

use super::matroska::{LazyDemuxer, Record, no_codec_private, units};
use super::mp4_source::Mp4Blocks;
use super::{Failure, Nal, NalBuf, TemporalUnit};
use crate::matroska::Frame;
use crate::mp4::{EnhancementLayerSets, with_enhancement_layer_sets};
use crate::spec::VideoCodec;

/// Where the blocks of a picked track come from
pub(super) enum Demuxed<'m> {
    Matroska(Box<LazyDemuxer>),
    /// A track of an MP4 file, read by remuxkit's reader. The movie it
    /// reads is borrowed for `'m`
    Mp4(Mp4Blocks<'m>),
}

/// One frame of a picked track, as its file stores it
pub(super) struct PickedFrame<'a> {
    /// In ticks of the file's timestamp scale
    pub(super) timestamp: u64,
    pub(super) data: Frame<'a>,
    /// `None` when the file states none
    pub(super) keyframe: Option<bool>,
}

impl Demuxed<'_> {
    /// The bytes the reads go through: a Matroska file's length, or the
    /// bytes of an MP4 track's blocks
    fn len(&self) -> u64 {
        match self {
            Demuxed::Matroska(demuxer) => demuxer.len(),
            Demuxed::Mp4(blocks) => blocks.len(),
        }
    }

    /// How many bytes of the Matroska file, or of the MP4 track's blocks,
    /// have been read
    fn bytes_read(&self) -> u64 {
        match self {
            Demuxed::Matroska(demuxer) => demuxer.bytes_read(),
            Demuxed::Mp4(blocks) => blocks.bytes_read(),
        }
    }

    /// The nanoseconds one tick of a block's timestamp lasts. An MP4
    /// track's times are whole nanoseconds
    fn timestamp_scale(&self) -> u64 {
        match self {
            Demuxed::Matroska(demuxer) => demuxer.timestamp_scale(),
            Demuxed::Mp4(_) => 1,
        }
    }

    /// The next frame of track `number`. `None` at the end. An MP4 track's
    /// reader reads that track alone
    fn next_frame_of(&mut self, number: u64) -> Result<Option<PickedFrame<'_>>, Failure> {
        match self {
            Demuxed::Matroska(demuxer) => {
                let frame = demuxer.next_frame_of(number)?;
                Ok(frame.map(|frame| PickedFrame {
                    timestamp: frame.timestamp,
                    data: &frame.data,
                    keyframe: frame.is_keyframe,
                }))
            }
            Demuxed::Mp4(blocks) => blocks.next(),
        }
    }
}

/// An open file with its HEVC track picked: a Matroska file, or an MP4
/// file whose movie `'m` borrows
pub(crate) struct Source<'m> {
    pub(super) demuxed: Demuxed<'m>,
    pub(super) number: u64,
    pub(super) record: Record,
    /// The enhancement layer's VPS, SPS and PPS from an MP4 track's
    /// `hvcE`. They go into the units of the layer
    /// (`with_enhancement_layer_sets`)
    pub(super) enhancement_layer: Option<EnhancementLayerSets>,
    /// How many blocks `next` has given
    pub(super) given: u64,
}

/// One block of the track: one access unit
pub(crate) struct Block<'a> {
    pub(crate) timestamp: u64,
    pub(crate) nals: Vec<Nal<'a>>,
    /// The block's frame as the file stores it
    pub(crate) frame: crate::matroska::Frame<'a>,
}

impl Source<'static> {
    /// The Matroska file `input` with track `track` picked, or its first
    /// HEVC video track
    pub(crate) fn open(input: &Path, track: Option<u64>) -> Result<Source<'static>, Failure> {
        Source::picked(LazyDemuxer::open(input)?, track)
    }

    /// The Matroska file `demuxer` reads, with track `track` picked, or its
    /// first HEVC video track
    pub(super) fn picked(
        demuxer: LazyDemuxer,
        track: Option<u64>,
    ) -> Result<Source<'static>, Failure> {
        let entry = demuxer.picked_entry(track, VideoCodec::Hevc)?;
        let number = entry.track_number().get();
        let record = Record::parse(entry.codec_private().ok_or_else(no_codec_private)?)?;

        Ok(Source {
            demuxed: Demuxed::Matroska(Box::new(demuxer)),
            number,
            record,
            enhancement_layer: None,
            given: 0,
        })
    }
}

impl Source<'_> {
    /// The bytes the reads of the track go through (`Demuxed::len`)
    pub(crate) fn len(&self) -> u64 {
        self.demuxed.len()
    }

    /// How many bytes the reads of the track have gone through
    pub(crate) fn bytes_read(&self) -> u64 {
        self.demuxed.bytes_read()
    }

    /// The number of the picked track: a Matroska TrackNumber, or an MP4
    /// track_ID
    pub(crate) fn track_number(&self) -> u64 {
        self.number
    }

    /// The nanoseconds one tick of a block's timestamp lasts
    pub(crate) fn timestamp_scale(&self) -> u64 {
        self.demuxed.timestamp_scale()
    }

    /// The VPS, SPS and PPS of the track's configuration record
    pub(super) fn parameter_sets(&self) -> &[NalBuf] {
        &self.record.parameter_sets
    }

    /// The SEI prefix NALs of the track's configuration record
    pub(super) fn prefix_seis(&self) -> &[NalBuf] {
        &self.record.prefix_seis
    }

    /// The next block of the track. `None` at the end. An MP4 track's
    /// enhancement layer takes the sets of its `hvcE` where it lacks them
    pub(crate) fn next(&mut self) -> Result<Option<Block<'_>>, Failure> {
        let length_size = self.record.length_size;
        let first = self.given == 0;
        let Some(frame) = self.demuxed.next_frame_of(self.number)? else {
            return Ok(None);
        };

        self.given += 1;
        let nals = units(frame.data, length_size);
        let nals = match &self.enhancement_layer {
            Some(sets) => with_enhancement_layer_sets(nals, first, sets),
            None => nals,
        };

        Ok(Some(Block {
            timestamp: frame.timestamp,
            nals,
            frame: frame.data,
        }))
    }
}

/// An open file with its AV1 track picked: a Matroska file, or an MP4 file
/// whose movie `'m` borrows
pub(crate) struct Av1Source<'m> {
    pub(super) demuxed: Demuxed<'m>,
    pub(super) number: u64,
    pub(super) uid: u64,
    /// The track's av1C
    pub(super) av1c: Vec<u8>,
    /// The track's width and height in pixels. `None` when its entry has
    /// no video fields
    pub(super) picture_size: Option<(u64, u64)>,
}

/// One block of an AV1 track: one temporal unit
pub(crate) struct Av1Block<'a> {
    pub(crate) timestamp: u64,
    pub(crate) unit: TemporalUnit<'a>,
    /// The keyframe flag of a SimpleBlock, or an MP4 sample's sync flag. A
    /// block in a BlockGroup states none, and is taken as no keyframe
    pub(crate) keyframe: bool,
}

impl Av1Source<'static> {
    /// The Matroska file `input` with track `track` picked, or its first AV1
    /// video track. Fails unless the track is AV1 and has its av1C
    pub(crate) fn open(input: &Path, track: Option<u64>) -> Result<Av1Source<'static>, Failure> {
        Av1Source::picked(LazyDemuxer::open(input)?, track)
    }

    /// The Matroska file `demuxer` reads, with track `track` picked, or its
    /// first AV1 video track. Fails unless the track is AV1 and has its
    /// av1C
    pub(super) fn picked(
        demuxer: LazyDemuxer,
        track: Option<u64>,
    ) -> Result<Av1Source<'static>, Failure> {
        let entry = demuxer.picked_entry(track, VideoCodec::Av1)?;
        let (number, uid) = (entry.track_number().get(), entry.track_uid().get());
        let av1c = entry.codec_private().ok_or_else(no_codec_private)?.to_vec();
        let picture_size =
            (entry.video()).map(|video| (video.pixel_width().get(), video.pixel_height().get()));

        Ok(Av1Source {
            demuxed: Demuxed::Matroska(Box::new(demuxer)),
            number,
            uid,
            av1c,
            picture_size,
        })
    }
}

impl Av1Source<'_> {
    /// The bytes the reads of the track go through (`Demuxed::len`)
    pub(crate) fn len(&self) -> u64 {
        self.demuxed.len()
    }

    /// How many bytes the reads of the track have gone through
    pub(crate) fn bytes_read(&self) -> u64 {
        self.demuxed.bytes_read()
    }

    /// The number of the picked track: a Matroska TrackNumber, or an MP4
    /// track_ID
    pub(crate) fn track_number(&self) -> u64 {
        self.number
    }

    /// The UID of the picked track. An MP4 track's is its track_ID, as the
    /// reader's TrackEntry of it holds
    pub(crate) fn track_uid(&self) -> u64 {
        self.uid
    }

    /// The picked track's av1C
    pub(crate) fn av1c(&self) -> &[u8] {
        &self.av1c
    }

    /// The picked track's width and height in pixels. `None` when its entry
    /// has no video fields
    pub(crate) fn picture_size(&self) -> Option<(u64, u64)> {
        self.picture_size
    }

    /// The nanoseconds one tick of a block's timestamp lasts
    pub(crate) fn timestamp_scale(&self) -> u64 {
        self.demuxed.timestamp_scale()
    }

    /// The next block of the track. `None` at the end
    pub(crate) fn next(&mut self) -> Result<Option<Av1Block<'_>>, Failure> {
        let frame = self.demuxed.next_frame_of(self.number)?;

        Ok(frame.map(|frame| Av1Block {
            timestamp: frame.timestamp,
            unit: frame.data,
            keyframe: frame.keyframe.unwrap_or(false),
        }))
    }
}
