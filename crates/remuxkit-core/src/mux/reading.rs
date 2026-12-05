use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use muxkit::{MatroskaFile, Packet};

use super::conversion::ConversionStage;
use super::encoded::EncodedRead;
use super::feed::Feeds;
use super::mp4::Mp4Track;
use super::one_track::OneTrackFile;
use super::piped::PipedFile;
use super::queue::{Lanes, Turn};
use super::{Mux, MuxError, of_packet, of_source};
use crate::spec::TrackSync;
use crate::watched::Watched;

/// Bytes of the input, read through the one handle its kept attachments
/// share. A handle each would run a file of a few hundred fonts into the
/// system's limit of open files
pub(super) struct Part {
    pub(super) file: Arc<Mutex<File>>,
    pub(super) at: u64,
    pub(super) end: u64,
}

impl Read for Part {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let most = (self.end - self.at).min(bytes.len() as u64) as usize;
        if most == 0 {
            return Ok(0);
        }

        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        file.seek(SeekFrom::Start(self.at))?;
        let read = file.read(&mut bytes[..most])?;
        self.at += read as u64;

        Ok(read)
    }
}

/// What the packets given of a track add up to, counted as the muxer
/// counts what it writes
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Given {
    pub(super) frames: u64,
    pub(super) bytes: u64,
}

impl Given {
    pub(super) fn add(&mut self, packet: &Packet<'_>) {
        let frames = packet.frames.iter().map(|frame| frame.len() as u64);
        let additions = packet.additions.iter().map(|(_, data)| data.len() as u64);

        self.frames += packet.frames.count() as u64;
        self.bytes += frames.chain(additions).sum::<u64>();
    }
}

/// Which read of its file gives a track's packets
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadBy {
    /// The one read of the file in its own order
    TheFile,
    /// A reader of the tracks of the file that have this sync
    Sync(TrackSync),
    /// A reader of the one track, which is named by its place among the
    /// output's tracks
    Track(usize),
    /// A reader of the fed track alone of the encode that is the source at
    /// this place among the job's sources
    Fed(usize),
}

/// One read of a file. A file is read once for the tracks that go out in
/// its own order, shifted ones among them, which the reader's lanes put
/// where their new times belong. A track the plan reads by itself has a
/// reader of its own, with the tracks of its file that share its sync: its
/// new times lie further from where the file has its blocks than the lanes
/// hold. The merge of the readers by time places it, as mkvmerge places a
/// synced track.
///
/// Each track of a WebM output has a reader of its own. A WebM file's
/// blocks never go back in time, and a file may hold its tracks' blocks in
/// another order than that. The merge of the readers by time puts them in
/// it.
///
/// Each kept track of an MP4 file has a reader of its own too
/// (`Mp4Track`).
///
/// A read of a file that ffmpeg reads is an ffmpeg of its own, which
/// writes the read's tracks on a pipe (`PipedFile`)
pub(super) struct Reader<'w, 'a, 'm> {
    pub(super) file: Reading<'w, 'a, 'm>,
    /// The file it reads, by its place among the job's sources
    pub(super) source: usize,
    /// Which of the file's tracks it reads
    pub(super) read_by: ReadBy,
    /// Whether it goes by the file's cue points, and sees no block of
    /// another track
    pub(super) by_cues: bool,
    pub(super) lanes: Lanes,
    /// The passes of its converted tracks, and the packets that wait for
    /// their frames
    pub(super) stage: ConversionStage,
    /// The encodes its tracks are fed to
    pub(super) feeds: Feeds,
    /// What the output takes of it next. `None` at its end
    pub(super) turn: Option<Turn>,
}

/// What a reader reads
pub(super) enum Reading<'w, 'a, 'm> {
    Matroska(Box<MatroskaFile<Watched<'w, 'a>>>),
    Mp4(Box<Mp4Track<'w, 'a, 'm>>),
    Piped(Box<PipedFile<'w, 'a>>),
    /// A file of one track, whose number is 0
    OneTrack(Box<dyn OneTrackFile + 'w>),
    /// ffmpeg's encode of a track of another reader, or the stream a bake
    /// wrote of one
    Encoded(Box<EncodedRead<'w>>),
}

impl<'w, 'a> Reading<'w, 'a, '_> {
    pub(super) fn matroska(&self) -> Option<&MatroskaFile<Watched<'w, 'a>>> {
        match self {
            Reading::Matroska(file) => Some(file.as_ref()),
            Reading::Mp4(_) | Reading::Piped(_) | Reading::OneTrack(_) | Reading::Encoded(_) => {
                None
            }
        }
    }

    pub(super) fn matroska_mut(&mut self) -> Option<&mut MatroskaFile<Watched<'w, 'a>>> {
        match self {
            Reading::Matroska(file) => Some(file.as_mut()),
            Reading::Mp4(_) | Reading::Piped(_) | Reading::OneTrack(_) | Reading::Encoded(_) => {
                None
            }
        }
    }

    pub(super) fn piped(&self) -> Option<&PipedFile<'w, 'a>> {
        match self {
            Reading::Piped(file) => Some(file.as_ref()),
            Reading::Matroska(_) | Reading::Mp4(_) | Reading::OneTrack(_) | Reading::Encoded(_) => {
                None
            }
        }
    }

    /// The bytes of the file that is read
    pub(super) fn file_length(&self) -> u64 {
        match self {
            Reading::Matroska(file) => file.len(),
            Reading::Mp4(track) => track.file_length(),
            Reading::Piped(file) => file.file_length(),
            Reading::OneTrack(file) => file.file_length(),
            Reading::Encoded(read) => read.file_length(),
        }
    }

    /// Whether the read met a block before 0 that it did not look for. An
    /// MP4 track's times are moved to 0 ahead of its read, and the read of
    /// a pipe leaves out what its move puts before 0
    pub(super) fn met_a_block_before_0(&self) -> bool {
        self.matroska()
            .is_some_and(MatroskaFile::met_a_block_before_0)
    }

    /// The time of the packet `next_packet` gives next, in the file's own
    /// count. `None` at the end. `source` is the file's place among the
    /// sources of `job`
    pub(super) fn next_time(
        &mut self,
        job: &Mux,
        source: usize,
    ) -> Result<Option<Duration>, MuxError> {
        match self {
            Reading::Matroska(file) => {
                let time = file.next_time();
                time.map_err(|error| of_packet(job, source, error))
            }
            Reading::Mp4(track) => {
                let time = track.next_time();
                time.map_err(|error| of_source(job, source, error))
            }
            Reading::Piped(file) => {
                let time = file.next_time();
                time.map_err(|error| of_source(job, source, error))
            }
            Reading::OneTrack(file) => {
                let time = file.next_time();
                time.map_err(|error| of_source(job, source, error))
            }
            Reading::Encoded(read) => Ok(read.next_time()),
        }
    }

    /// The number, in its file, of the track of the next packet
    pub(super) fn next_track(&mut self, job: &Mux, source: usize) -> Result<Option<u64>, MuxError> {
        match self {
            Reading::Matroska(file) => {
                let number = file.next_track();
                number.map_err(|error| of_packet(job, source, error))
            }
            Reading::Mp4(track) => {
                let number = track.number();
                Ok(self.next_time(job, source)?.map(|_| number))
            }
            Reading::Piped(file) => {
                let number = file.next_track();
                number.map_err(|error| of_source(job, source, error))
            }
            Reading::OneTrack(_) => Ok(self.next_time(job, source)?.map(|_| 0)),
            Reading::Encoded(read) => Ok(read.next_track()),
        }
    }

    /// The next packet, with its track's number in its file
    pub(super) fn next_packet(
        &mut self,
        job: &Mux,
        source: usize,
    ) -> Result<Option<(u64, Packet<'_>)>, MuxError> {
        match self {
            Reading::Matroska(file) => {
                let next = file.next_packet();
                next.map_err(|error| of_packet(job, source, error))
            }
            Reading::Mp4(track) => {
                let number = track.number();
                let next = track.next_packet();
                let next = next.map_err(|error| of_source(job, source, error))?;
                Ok(next.map(|packet| (number, packet)))
            }
            Reading::Piped(file) => {
                let next = file.next_packet();
                next.map_err(|error| of_source(job, source, error))
            }
            Reading::OneTrack(file) => {
                let next = file.next_packet();
                let next = next.map_err(|error| of_source(job, source, error))?;
                Ok(next.map(|packet| (0, packet)))
            }
            Reading::Encoded(read) => Ok(read.next_packet()),
        }
    }

    /// What the read met and went on from
    pub(super) fn take_warnings(&mut self) -> Vec<String> {
        self.take_warnings_noting_frames_left_out().0
    }

    /// What the read met and went on from, and whether it left frames out
    /// past the file's start: where a Matroska file is cut short or
    /// damaged, or a bare stream ends inside a frame. An MP4 track that ends
    /// at a sample the file ends inside is not noted. A metadata file for
    /// such a track holds more entries than the track gives frames, which
    /// fails its pass
    pub(super) fn take_warnings_noting_frames_left_out(&mut self) -> (Vec<String>, bool) {
        match self {
            Reading::Matroska(file) => {
                let met = file.take_warnings();
                let cut = |warning: &muxkit::Warning| {
                    matches!(
                        warning,
                        muxkit::Warning::CutShort { .. } | muxkit::Warning::Damaged { .. }
                    )
                };
                let left_out = met.iter().any(cut);
                (met.iter().map(ToString::to_string).collect(), left_out)
            }
            Reading::Mp4(track) => (track.take_warnings(), false),
            Reading::Piped(file) => (file.take_warnings(), false),
            Reading::OneTrack(file) => {
                let left_out = file.left_a_frame_out_past_its_start();
                (file.take_warnings(), left_out)
            }
            Reading::Encoded(_) => (Vec::new(), false),
        }
    }

    /// The frame rate of the header of an IVF file that is read, a
    /// numerator and a denominator
    pub(super) fn ivf_rate(&self) -> Option<(u32, u32)> {
        match self {
            Reading::OneTrack(file) => file.ivf_rate(),
            Reading::Matroska(_) | Reading::Mp4(_) | Reading::Piped(_) | Reading::Encoded(_) => {
                None
            }
        }
    }

    /// The frames of the file's track that the reader leaves out ahead of
    /// every frame it gives. A bare stream's leading pictures are such
    /// frames
    pub(super) fn frames_left_out_at_its_start(&self) -> u64 {
        match self {
            Reading::OneTrack(file) => file.frames_left_out_at_its_start(),
            Reading::Matroska(_) | Reading::Mp4(_) | Reading::Piped(_) | Reading::Encoded(_) => 0,
        }
    }
}

/// The reader of the track at `place` among the tracks of `job`: its file,
/// and which read of the file. The tracks of an encode and of a bake are
/// read by the one read of its stream
pub(super) fn reader_of(job: &Mux, place: usize) -> (usize, ReadBy) {
    let track = &job.tracks[place];
    let read_by = match track.sync.filter(|_| track.alone) {
        _ if job.made_of(track.source).is_some() => ReadBy::TheFile,
        _ if job.webm || job.reads_mp4(track.source) => ReadBy::Track(place),
        Some(sync) => ReadBy::Sync(sync),
        None => ReadBy::TheFile,
    };

    (track.source, read_by)
}

/// The reader of the track that the encode or the bake at `source` among
/// the sources of `job` is fed (`Mux::fed_of`): its file, and which read of
/// the file. A track of an MP4 file, and any track of a WebM job, has a
/// reader of its own. So has a track that ffmpeg's pipe reads alone for its
/// encode (`Encoding::read_alone`). Any other is read by the one read of
/// its file
pub(super) fn fed_reader_of(job: &Mux, source: usize) -> Option<(usize, ReadBy)> {
    let (fed, _) = job.fed_of(source)?;
    let alone = job.encoding(source).is_some_and(|e| e.read_alone.is_some());
    let read_by = match job.webm || job.reads_mp4(fed) || alone {
        true => ReadBy::Fed(source),
        false => ReadBy::TheFile,
    };

    Some((fed, read_by))
}

/// The numbers of the fed tracks that the reader of `read_by` of the file at
/// `source` reads, each with the source of its encode or its bake
pub(super) fn fed_by(job: &Mux, source: usize, read_by: ReadBy) -> Vec<(u64, usize)> {
    let encodes = (0..job.sources.len()).filter_map(|encode| {
        let (_, fed_number) = job.fed_of(encode)?;
        let reader = fed_reader_of(job, encode)?;
        (reader == (source, read_by)).then_some((fed_number, encode))
    });

    encodes.collect()
}
