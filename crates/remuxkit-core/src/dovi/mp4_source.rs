use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::Failure;
use super::convert::{Pass, Summary};
use super::matroska::{Record, no_codec_private, pass_over_av1_track, pass_over_hevc_track};
use super::source::{Av1Source, Demuxed, PickedFrame, Source};
use super::writer::UnitWriter;
use crate::mp4::{
    EnhancementLayerSets, EntryError, FileOrderReader, MatroskaEntry, MediaFacts, Move, Movie,
    Mp4Error, Track, TrackBlocks, TrackClock, lengthened_to_start_at_0,
};
use crate::spec::VideoCodec;

/// An MP4 file with its movie read. The reads of a track borrow the
/// movie's tables
pub(crate) struct Mp4Movie {
    path: PathBuf,
    movie: Movie,
}

/// What the read of an MP4 track does when its move leaves a block before 0
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlocksBeforeZero {
    /// The track is moved further, so that its earliest frame is at 0. The
    /// pass reads so. Its RPU file and its HDR10+ JSON hold no times. A
    /// kept track the reader times is at 0 or later after the job's move.
    /// The feed of a decode reads so too. No file a decode writes holds the
    /// time of a fed block
    MoveTrack,
    /// The read fails at such a block. The carry reads so. It pairs the
    /// source's frames with the encode's by the move it gives. The bake
    /// reads the enhancement layer and the RPUs so, at the carry's move
    Fail,
}

/// A video track of an MP4 file that the pass reads
struct PickedTrack<'m> {
    track_id: u32,
    entry: MatroskaEntry,
    codec: VideoCodec,
    clock: TrackClock<'m>,
    /// What is added to each block's time after the track's edit
    moved: Move,
}

/// The blocks of one MP4 track, read in the order their bytes lie in the
/// file
pub(super) struct Mp4Blocks<'m> {
    track_id: u32,
    reader: FileOrderReader<'m, File>,
}

impl Mp4Movie {
    /// The MP4 file `input`, with its movie read
    pub(crate) fn open(input: &Path) -> Result<Mp4Movie, Failure> {
        let mut file = BufReader::new(File::open(input)?);
        let movie = Movie::read(&mut file).map_err(mp4_failure)?;

        Ok(Mp4Movie {
            path: input.to_owned(),
            movie,
        })
    }

    /// The HEVC track `track`, by its `tkhd` track_ID, or the file's first
    /// HEVC video track. Its blocks are timed by its edit list and moved by
    /// `moved_nanos`, then as `before_zero` says (`picked`). Fails unless
    /// the track is there, is HEVC and the reader times it
    pub(crate) fn hevc_source(
        &self,
        track: Option<u64>,
        moved_nanos: i64,
        before_zero: BlocksBeforeZero,
    ) -> Result<Source<'_>, Failure> {
        let picked = self.picked(track, &[VideoCodec::Hevc], moved_nanos, before_zero)?;
        self.hevc_source_of(picked)
    }

    /// The AV1 track `track`, by its `tkhd` track_ID, or the file's first
    /// AV1 video track. Its blocks are timed by its edit list and moved by
    /// `moved_nanos`, then as `before_zero` says (`picked`). Fails unless
    /// the track is there, is AV1 and the reader times it
    pub(crate) fn av1_source(
        &self,
        track: Option<u64>,
        moved_nanos: i64,
        before_zero: BlocksBeforeZero,
    ) -> Result<Av1Source<'_>, Failure> {
        let picked = self.picked(track, &[VideoCodec::Av1], moved_nanos, before_zero)?;
        self.av1_source_of(picked)
    }

    /// The HEVC track `track`, by its `tkhd` track_ID, or the file's first
    /// HEVC video track, as the feed of a decode reads it. Its blocks are
    /// timed by its edit list. A track whose earliest block lies before 0
    /// is moved to put that block at 0. The data of the TrackEntry that
    /// remuxkit's reader makes of the track comes with it, numbered by its
    /// track_ID. Fails unless the track is there, is HEVC and the reader
    /// times it
    pub(crate) fn hevc_feed(&self, track: Option<u64>) -> Result<(Source<'_>, Vec<u8>), Failure> {
        let picked = self.picked(track, &[VideoCodec::Hevc], 0, BlocksBeforeZero::MoveTrack)?;
        let entry = picked.entry.track_entry_data(picked.track_id.into());

        Ok((self.hevc_source_of(picked)?, entry))
    }

    /// The AV1 track `track`, by its `tkhd` track_ID, or the file's first
    /// AV1 video track, as the feed of a decode reads it. Its blocks are
    /// timed by its edit list. A track whose earliest block lies before 0
    /// is moved to put that block at 0. The data of the TrackEntry that
    /// remuxkit's reader makes of the track comes with it, numbered by its
    /// track_ID. Fails unless the track is there, is AV1 and the reader
    /// times it
    pub(crate) fn av1_feed(&self, track: Option<u64>) -> Result<(Av1Source<'_>, Vec<u8>), Failure> {
        let picked = self.picked(track, &[VideoCodec::Av1], 0, BlocksBeforeZero::MoveTrack)?;
        let entry = picked.entry.track_entry_data(picked.track_id.into());

        Ok((self.av1_source_of(picked)?, entry))
    }

    /// The `mdhd` timescale of track `track`, by its `tkhd` track_ID. Fails
    /// unless the file has the track
    pub(crate) fn timescale_of(&self, track: u64) -> Result<u32, Failure> {
        Ok(self.track_of(track)?.media.timescale)
    }

    /// Track `track`, by its `tkhd` track_ID. Fails unless the file has it
    fn track_of(&self, track: u64) -> Result<&Track, Failure> {
        let found = u32::try_from(track)
            .ok()
            .and_then(|id| self.movie.track(id));

        found.ok_or_else(|| Failure::Stream(format!("the file has no track {track}")))
    }

    /// The video track `track`, by its `tkhd` track_ID, or the file's first
    /// video track of one of `codecs`. Fails unless the track is there, is
    /// of one of `codecs` and the reader times it.
    ///
    /// Its blocks are timed by its edit list, then moved by `moved_nanos`.
    /// A move that leaves the earliest frame before 0 is made longer to put
    /// that frame at 0 when `before_zero` says so
    fn picked(
        &self,
        track: Option<u64>,
        codecs: &[VideoCodec],
        moved_nanos: i64,
        before_zero: BlocksBeforeZero,
    ) -> Result<PickedTrack<'_>, Failure> {
        let mut input = BufReader::new(File::open(&self.path)?);
        let mut entry_of = |track: &Track| match MatroskaEntry::read(&self.movie, track, &mut input)
        {
            Ok(entry) => Ok(entry),
            Err(EntryError::Refused(refusal)) => Err(Failure::Stream(format!(
                "track {} cannot be read: {refusal}",
                track.header.track_id
            ))),
            Err(EntryError::Read(error)) => Err(mp4_failure(error)),
        };
        let video_codec = |entry: &MatroskaEntry| {
            let video = matches!(entry.media, MediaFacts::Video(_));
            (VideoCodec::ALL.into_iter()).find(|codec| video && codec.codec_id() == entry.codec_id)
        };
        let names = || {
            let names: Vec<String> = codecs.iter().map(ToString::to_string).collect();
            names.join(" or ")
        };

        let (track, entry, codec) = match track {
            Some(number) => {
                let track = self.track_of(number)?;
                let entry = entry_of(track)?;
                let codec = video_codec(&entry).filter(|codec| codecs.contains(codec));
                let codec = codec
                    .ok_or_else(|| Failure::Stream(format!("track {number} is not {}", names())))?;
                (track, entry, codec)
            }
            None => {
                let mut first = None;
                for track in &self.movie.tracks {
                    // a track the reader refuses is passed over, as one of
                    // another codec is
                    let Ok(entry) = entry_of(track) else {
                        continue;
                    };
                    if let Some(codec) = video_codec(&entry).filter(|codec| codecs.contains(codec))
                    {
                        first = Some((track, entry, codec));
                        break;
                    }
                }

                first.ok_or_else(|| {
                    Failure::Stream(format!("the file has no {} video track", names()))
                })?
            }
        };

        let track_id = track.header.track_id;
        let clock =
            TrackClock::of(track, self.movie.timescale, entry.packing).map_err(|refusal| {
                Failure::Stream(format!("track {track_id} cannot be read: {refusal}"))
            })?;
        let nanos = match before_zero {
            BlocksBeforeZero::MoveTrack => lengthened_to_start_at_0(moved_nanos, clock.start()),
            BlocksBeforeZero::Fail => moved_nanos,
        };

        Ok(PickedTrack {
            track_id,
            entry,
            codec,
            clock,
            moved: Move { nanos },
        })
    }

    /// The source of `picked`, an HEVC track
    fn hevc_source_of<'m>(&'m self, picked: PickedTrack<'m>) -> Result<Source<'m>, Failure> {
        let hvcc = picked.entry.codec_private.as_deref();
        let record = Record::parse(hvcc.ok_or_else(no_codec_private)?)?;
        let hvce = picked.entry.enhancement_layer.as_deref();
        let enhancement_layer = hvce.map(EnhancementLayerSets::of_hvce).transpose()?;

        Ok(Source {
            number: picked.track_id.into(),
            record,
            enhancement_layer: enhancement_layer.flatten(),
            given: 0,
            demuxed: Demuxed::Mp4(self.blocks(&picked)?),
        })
    }

    /// The source of `picked`, an AV1 track
    fn av1_source_of<'m>(&'m self, picked: PickedTrack<'m>) -> Result<Av1Source<'m>, Failure> {
        let av1c = (picked.entry.codec_private.clone()).ok_or_else(no_codec_private)?;
        let picture_size = match &picked.entry.media {
            MediaFacts::Video(video) => Some((video.width.into(), video.height.into())),
            MediaFacts::Audio(_) | MediaFacts::Subtitles => None,
        };

        Ok(Av1Source {
            number: picked.track_id.into(),
            av1c,
            picture_size,
            demuxed: Demuxed::Mp4(self.blocks(&picked)?),
        })
    }

    /// The reads of the blocks of `picked`
    fn blocks<'m>(&self, picked: &PickedTrack<'m>) -> Result<Mp4Blocks<'m>, Failure> {
        let track_id = picked.track_id;
        let blocks = TrackBlocks::new(track_id, &picked.clock, picked.moved, picked.entry.payload);
        let input = File::open(&self.path)?;
        let reader = FileOrderReader::new(input, self.movie.file_length, vec![blocks])?;

        Ok(Mp4Blocks { track_id, reader })
    }
}

impl Mp4Blocks<'_> {
    /// The bytes of the track's blocks
    pub(super) fn len(&self) -> u64 {
        self.reader.bytes()
    }

    /// How many bytes of the track's blocks have been read
    pub(super) fn bytes_read(&self) -> u64 {
        self.reader.bytes_read()
    }

    /// The next block of the track. `None` at the end. Its time is in
    /// nanoseconds
    pub(super) fn next(&mut self) -> Result<Option<PickedFrame<'_>>, Failure> {
        let track_id = self.track_id;
        let Some(frame) = self.reader.next().map_err(mp4_failure)? else {
            return Ok(None);
        };
        let timestamp = block_nanos(track_id, frame.time)?;

        Ok(Some(PickedFrame {
            timestamp,
            data: frame.data,
            keyframe: Some(frame.keyframe),
        }))
    }
}

/// `time`, the nanoseconds of a block of the track `track_id` after its
/// move. Fails for a time before 0
fn block_nanos(track_id: u32, time: i64) -> Result<u64, Failure> {
    u64::try_from(time)
        .map_err(|_| Failure::Stream(format!("a block of track {track_id} lies before the start")))
}

/// The failure of a read of an MP4 file
fn mp4_failure(error: Mp4Error) -> Failure {
    match error {
        Mp4Error::Io(error) => Failure::Io(error),
        other => Failure::Stream(other.to_string()),
    }
}

/// One pass over the video track `track` of the MP4 file `input`, by its
/// `tkhd` track_ID, or over its first HEVC or AV1 video track. Its blocks
/// are moved by `moved_nanos`, and further when that leaves one before 0
/// (`Mp4Movie::picked`). The track's codec picks how its blocks reach the
/// pass
pub(super) fn mp4<W: UnitWriter>(
    input: &Path,
    track: Option<u64>,
    moved_nanos: i64,
    pass: Pass<W>,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(Summary, W), Failure> {
    let movie = Mp4Movie::open(input)?;
    let before_zero = BlocksBeforeZero::MoveTrack;
    let picked = movie.picked(track, &VideoCodec::ALL, moved_nanos, before_zero)?;

    match picked.codec {
        VideoCodec::Hevc => {
            let source = movie.hevc_source_of(picked)?;
            pass_over_hevc_track(source, pass, progress, cancel)
        }
        VideoCodec::Av1 => {
            let source = movie.av1_source_of(picked)?;
            pass_over_av1_track(source, pass, progress, cancel)
        }
    }
}
