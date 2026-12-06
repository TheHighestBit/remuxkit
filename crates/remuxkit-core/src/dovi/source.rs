use std::path::Path;

use muxkit::ebml::{first_child, read_uint};
use muxkit::{Frame, id};

use super::matroska::{MatroskaBlocks, Record, no_codec_private, units};
use super::mp4_source::Mp4Blocks;
use super::{Failure, Nal, NalBuf, TemporalUnit};
use crate::mp4::{EnhancementLayerSets, with_enhancement_layer_sets};
use crate::spec::VideoCodec;

/// Where the blocks of a picked track come from
pub(super) enum Demuxed<'m> {
    /// A track of a Matroska file, read by remuxkit's reader
    Matroska(Box<MatroskaBlocks>),
    /// A track of an MP4 file, read by remuxkit's reader. The movie it
    /// reads is borrowed for `'m`
    Mp4(Mp4Blocks<'m>),
}

/// One frame of a picked track, as its file stores it
pub(super) struct PickedFrame<'a> {
    /// In ticks of the file's timestamp scale
    pub(super) timestamp: u64,
    pub(super) data: Frame<'a>,
    /// A SimpleBlock's flag, or whether a BlockGroup names no ReferenceBlock.
    /// An MP4 sample's sync flag
    pub(super) keyframe: bool,
}

impl Demuxed<'_> {
    /// The bytes the reads go through: a Matroska file's length, or the
    /// bytes of an MP4 track's blocks
    fn len(&self) -> u64 {
        match self {
            Demuxed::Matroska(blocks) => blocks.len(),
            Demuxed::Mp4(blocks) => blocks.len(),
        }
    }

    /// How many bytes of the Matroska file, or of the MP4 track's blocks,
    /// have been read
    fn bytes_read(&self) -> u64 {
        match self {
            Demuxed::Matroska(blocks) => blocks.bytes_read(),
            Demuxed::Mp4(blocks) => blocks.bytes_read(),
        }
    }

    /// The nanoseconds one tick of a block's timestamp lasts. An MP4
    /// track's times are whole nanoseconds
    fn timestamp_scale(&self) -> u64 {
        match self {
            Demuxed::Matroska(blocks) => blocks.timestamp_scale(),
            Demuxed::Mp4(_) => 1,
        }
    }

    /// The next frame of the picked track. `None` at the end
    fn next_frame(&mut self) -> Result<Option<PickedFrame<'_>>, Failure> {
        match self {
            Demuxed::Matroska(blocks) => blocks.next(),
            Demuxed::Mp4(blocks) => blocks.next(),
        }
    }

    /// What the read of a Matroska file met and went on from. An MP4
    /// track's read meets nothing it goes on from
    fn take_warnings(&mut self) -> Vec<String> {
        match self {
            Demuxed::Matroska(blocks) => blocks.take_warnings(),
            Demuxed::Mp4(_) => Vec::new(),
        }
    }
}

/// An open file with its HEVC track picked: a Matroska file, or an MP4
/// file whose movie `'m` borrows
pub(crate) struct Source<'m> {
    pub(super) demuxed: Demuxed<'m>,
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
    pub(crate) frame: muxkit::Frame<'a>,
}

impl Source<'static> {
    /// The Matroska file `input` with track `track` picked, or its first
    /// HEVC video track
    pub(crate) fn open(input: &Path, track: Option<u64>) -> Result<Source<'static>, Failure> {
        Source::of_matroska(MatroskaBlocks::open(input, track, VideoCodec::Hevc)?)
    }

    /// `open`, with the data of the track's entry. The entry fits the
    /// frames the reader gives. A feed of the frames goes under it
    pub(crate) fn matroska_feed(
        input: &Path,
        track: Option<u64>,
    ) -> Result<(Source<'static>, Vec<u8>), Failure> {
        let blocks = MatroskaBlocks::open(input, track, VideoCodec::Hevc)?;
        let entry = blocks.entry().data().to_vec();

        Ok((Source::of_matroska(blocks)?, entry))
    }

    /// The HEVC track whose blocks `blocks` reads
    pub(super) fn of_matroska(blocks: MatroskaBlocks) -> Result<Source<'static>, Failure> {
        let codec_private = blocks.entry().codec_private();
        let record = Record::parse(codec_private.ok_or_else(no_codec_private)?)?;

        Ok(Source {
            demuxed: Demuxed::Matroska(Box::new(blocks)),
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
        let Some(frame) = self.demuxed.next_frame()? else {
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

    /// What the read met and went on from
    pub(crate) fn take_warnings(&mut self) -> Vec<String> {
        self.demuxed.take_warnings()
    }
}

/// An open file with its AV1 track picked: a Matroska file, or an MP4 file
/// whose movie `'m` borrows
pub(crate) struct Av1Source<'m> {
    pub(super) demuxed: Demuxed<'m>,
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
    /// The keyframe flag of a SimpleBlock, or whether a BlockGroup names no
    /// ReferenceBlock. An MP4 sample's sync flag
    pub(crate) keyframe: bool,
}

impl Av1Source<'static> {
    /// The Matroska file `input` with track `track` picked, or its first AV1
    /// video track. Fails unless the track is AV1 and has its av1C
    pub(crate) fn open(input: &Path, track: Option<u64>) -> Result<Av1Source<'static>, Failure> {
        Av1Source::of_matroska(MatroskaBlocks::open(input, track, VideoCodec::Av1)?)
    }

    /// `open`, with the data of the track's entry. The entry fits the
    /// frames the reader gives. A feed of the frames goes under it
    pub(crate) fn matroska_feed(
        input: &Path,
        track: Option<u64>,
    ) -> Result<(Av1Source<'static>, Vec<u8>), Failure> {
        let blocks = MatroskaBlocks::open(input, track, VideoCodec::Av1)?;
        let entry = blocks.entry().data().to_vec();

        Ok((Av1Source::of_matroska(blocks)?, entry))
    }

    /// The AV1 track whose blocks `blocks` reads. Fails unless the track has
    /// its av1C. A side the entry's Video leaves out is 0
    pub(super) fn of_matroska(blocks: MatroskaBlocks) -> Result<Av1Source<'static>, Failure> {
        let entry = blocks.entry();
        let av1c = entry.codec_private().ok_or_else(no_codec_private)?.to_vec();
        let side = |video: &[u8], id| -> Result<u64, Failure> {
            let found = first_child(video, id)?;
            Ok(found
                .map(|side| read_uint(side.data))
                .transpose()?
                .unwrap_or(0))
        };
        let picture_size = match entry.child(id::VIDEO) {
            Some(video) => Some((
                side(video, id::PIXEL_WIDTH)?,
                side(video, id::PIXEL_HEIGHT)?,
            )),
            None => None,
        };

        Ok(Av1Source {
            demuxed: Demuxed::Matroska(Box::new(blocks)),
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
        let frame = self.demuxed.next_frame()?;

        Ok(frame.map(|frame| Av1Block {
            timestamp: frame.timestamp,
            unit: frame.data,
            keyframe: frame.keyframe,
        }))
    }

    /// What the read met and went on from
    pub(crate) fn take_warnings(&mut self) -> Vec<String> {
        self.demuxed.take_warnings()
    }
}
