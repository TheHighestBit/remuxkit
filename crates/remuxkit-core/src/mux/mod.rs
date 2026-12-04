//! A new Matroska or WebM file written by remuxkit's own muxer

mod adts;
mod adts_source;
#[cfg(test)]
mod adts_source_tests;
#[cfg(test)]
mod adts_tests;
mod annex_b;
#[cfg(test)]
mod annex_b_tests;
mod b_pictures;
#[cfg(test)]
mod b_pictures_tests;
mod bare_entry;
mod conversion;
#[cfg(test)]
mod conversion_entry_tests;
#[cfg(test)]
mod conversion_held_tests;
#[cfg(test)]
mod conversion_left_out_tests;
#[cfg(test)]
mod conversion_read_out_tests;
#[cfg(test)]
mod conversion_tests;
mod flac_end_tags;
#[cfg(test)]
mod flac_end_tags_tests;
mod flac_frame_numbers;
#[cfg(test)]
mod flac_frame_numbers_tests;
mod frame_run;
#[cfg(test)]
mod frame_run_tests;
mod h264_access_units;
#[cfg(test)]
mod h264_access_units_tests;
#[cfg(test)]
mod h264_first_slice_tests;
#[cfg(test)]
mod h264_parameter_sets_tests;
mod h264_record;
#[cfg(test)]
mod h264_record_tests;
mod h264_stream;
#[cfg(test)]
mod h264_stream_tests;
mod h264_syntax;
#[cfg(test)]
mod h264_syntax_tests;
mod hevc_access_units;
#[cfg(test)]
mod hevc_access_units_tests;
mod hevc_record;
#[cfg(test)]
mod hevc_record_tests;
mod hevc_stream;
#[cfg(test)]
mod hevc_stream_tests;
mod hevc_syntax;
#[cfg(test)]
mod hevc_syntax_tests;
mod ivf_source;
#[cfg(test)]
mod ivf_source_tests;
mod mp4;
#[cfg(test)]
mod mp4_tests;
mod mpeg_video_headers;
#[cfg(test)]
mod mpeg_video_headers_tests;
mod mpeg_video_times;
#[cfg(test)]
mod mpeg_video_times_tests;
mod nal_stream;
mod ogg_tags;
#[cfg(test)]
mod ogg_tags_tests;
mod one_track;
mod pcm;
#[cfg(test)]
mod pcm_tests;
mod piped;
#[cfg(test)]
mod piped_avi_tests;
#[cfg(test)]
mod piped_bare_picture_tests;
#[cfg(test)]
mod piped_cancel_tests;
mod piped_clock;
#[cfg(test)]
mod piped_clock_tests;
mod piped_decode_times;
#[cfg(test)]
mod piped_decode_times_tests;
mod piped_entry;
#[cfg(test)]
mod piped_entry_tests;
mod piped_ffmpeg;
#[cfg(test)]
mod piped_ffmpeg_tests;
#[cfg(test)]
mod piped_flv_tests;
#[cfg(test)]
mod piped_head_tests;
#[cfg(test)]
mod piped_lpcm_tests;
mod piped_ogg;
#[cfg(test)]
mod piped_ogg_tests;
#[cfg(test)]
mod piped_picture_tests;
mod piped_record;
#[cfg(test)]
mod piped_record_tests;
mod piped_scratch;
#[cfg(test)]
mod piped_scratch_tests;
mod piped_sound;
#[cfg(test)]
mod piped_sound_ahead_tests;
#[cfg(test)]
mod piped_sound_tests;
#[cfg(test)]
mod piped_sound_ticks_tests;
#[cfg(test)]
mod piped_steps_tests;
#[cfg(test)]
mod piped_subtitle_tests;
mod piped_subtitles;
#[cfg(test)]
mod piped_tests;
mod piped_text_copy;
#[cfg(test)]
mod piped_text_copy_tests;
#[cfg(test)]
mod piped_times_tests;
#[cfg(test)]
mod piped_wav_tests;
mod queue;
#[cfg(test)]
mod several_sources_tests;
mod sound_frames;
#[cfg(test)]
mod sound_frames_tests;
mod ssa;
mod ssa_event_order;
#[cfg(test)]
mod ssa_event_order_tests;
#[cfg(test)]
mod ssa_tests;
mod subrip;
#[cfg(test)]
mod subrip_tests;
mod sync;
mod tap;
#[cfg(test)]
mod tests;
mod utf16;
#[cfg(test)]
mod utf16_tests;
mod vc1_private;
#[cfg(test)]
mod vc1_private_tests;
mod vobsub;
#[cfg(test)]
mod vobsub_tests;
mod vorbis_times;
#[cfg(test)]
mod vorbis_times_tests;
#[cfg(test)]
mod webm_tests;
mod windows_1252;
#[cfg(test)]
mod windows_1252_tests;

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Cursor, IntoInnerError, Read, Seek, SeekFrom};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use muxkit::ebml::children;
use muxkit::encoding::{ContentEncoding, unread_encoding};
use muxkit::{
    AddedAttachment, AttachedFile, Attachment, AttachmentData, BlockAdditionMapping, DocType,
    EntryEdits, Head, MatroskaFile, Muxer, MuxerOptions, Packet, Tags, TimestampScale, TrackEntry,
    TrackNumber, id,
};

use self::adts_source::AdtsTrack;
use self::conversion::ConversionStage;
use self::h264_stream::open_bare_h264;
pub(crate) use self::h264_stream::read_first_sps;
use self::hevc_stream::open_bare_hevc;
pub(crate) use self::hevc_stream::{BareHevc, UNTIMED_FRAME_NANOS};
pub(crate) use self::ivf_source::IvfFile;
use self::ivf_source::IvfTrack;
use self::mp4::{Asked, Mp4Track};
pub(crate) use self::mpeg_video_headers::starts_at_an_i_picture;
use self::one_track::OneTrackFile;
pub(crate) use self::piped::Remuxing;
use self::piped::{AskedOfPipe, PipedFile};
pub(crate) use self::piped_clock::PipedClock;
use self::piped_scratch::scratch_of_read;
pub(crate) use self::piped_sound::PipedSound;
pub(crate) use self::piped_subtitles::PipedSubtitles;
pub(crate) use self::piped_text_copy::TextCopy;
use self::queue::{Lanes, Turn};
pub(crate) use self::ssa::starts_a_named_section;
pub(crate) use self::ssa_event_order::{
    ssa_event_outside_the_events, ssa_events_reordered, ssa_script_in_ffmpegs_order,
};
use self::sync::{SyncedPackets, stretched_nanos};
use self::tap::Tap;
pub(crate) use self::utf16::utf8_of_utf16;
use crate::backends::mkvmerge::font_media_type;
use crate::cover::attachment_media_type;
use crate::dovi::{Conversion, job_outcome};
use crate::extract::subtitle_blocks_counted;
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::mp4::Movie;
use crate::spec::{Edit, TrackSync};
use crate::tools::ToolProgram;
use crate::watched::{KilledAtCancel, Watch, Watched, heard_a_cancel};

/// The write buffer of the output
const WRITE_BUFFER: usize = 1 << 20;

/// The bytes of an attached file's start that its media type is told by
const START_BYTES: u64 = 64;

/// The media type of a kept attachment whose own a FileMediaType cannot
/// hold
const UNTOLD_MEDIA_TYPE: &str = "application/octet-stream";

/// The BlockAddID under which a WebM file's blocks hold ITU-T T.35
/// metadata, and the BlockAddIDType that says so in a Matroska file
const T35_BLOCK_ADD_ID: u64 = 4;
const T35_MAPPING_TYPE: u64 = 4;

/// The CodecID of a track of DVD subtitle pictures
const VOBSUB_CODEC_ID: &[u8] = b"S_VOBSUB";

/// A file that the tracks of a mux are read from, by what reads it
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    Matroska(PathBuf),
    /// An MP4 file that remuxkit's MP4 reader reads
    Mp4(PathBuf),
    /// A file of another kind, which ffmpeg writes as Matroska on a pipe
    Remuxed(Remuxing),
    /// A bare ADTS file of AAC, which remuxkit's ADTS reader reads
    Adts(PathBuf),
    /// A bare H.264 stream, which remuxkit's framer reads
    BareH264(PathBuf),
    /// A bare HEVC stream, which remuxkit's framer reads
    BareHevc(BareHevc),
    /// An IVF file of AV1, which remuxkit's IVF reader reads
    Ivf(IvfFile),
}

impl Source {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Source::Matroska(path)
            | Source::Mp4(path)
            | Source::Adts(path)
            | Source::BareH264(path) => path,
            Source::Remuxed(remuxing) => &remuxing.path,
            Source::BareHevc(stream) => &stream.path,
            Source::Ivf(ivf) => &ivf.path,
        }
    }

    fn is_mp4(&self) -> bool {
        matches!(self, Source::Mp4(_))
    }

    fn remuxing(&self) -> Option<&Remuxing> {
        match self {
            Source::Remuxed(remuxing) => Some(remuxing),
            Source::Matroska(_)
            | Source::Mp4(_)
            | Source::Adts(_)
            | Source::BareH264(_)
            | Source::BareHevc(_)
            | Source::Ivf(_) => None,
        }
    }

    /// Whether the source is a file of one track that a reader of
    /// remuxkit's own reads
    fn holds_one_track(&self) -> bool {
        match self {
            Source::Adts(_) | Source::BareH264(_) | Source::BareHevc(_) | Source::Ivf(_) => true,
            Source::Matroska(_) | Source::Mp4(_) | Source::Remuxed(_) => false,
        }
    }
}

/// A new Matroska or WebM file of tracks of Matroska and MP4 files and of
/// files ffmpeg reads, each as its file has it or with its times corrected.
/// A track's frames may go through a conversion on their way
/// (`MuxedTrack::conversion`)
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Mux {
    /// The files the tracks are read from: the input, then the job's
    /// extras in their order. The title, the chapters, the attachments
    /// and the tags of the whole file are the input's, and so is the
    /// TimestampScale where the input is a Matroska file. An input that
    /// ffmpeg reads gives them with its kept tracks, and none without one
    pub(crate) sources: Vec<Source>,
    pub(crate) output: PathBuf,
    /// Whether the output is a WebM file. Its blocks then lie in the order
    /// of their times, whatever order its sources have them in, and its
    /// ticks are milliseconds
    pub(crate) webm: bool,
    /// The output's tracks, in its order
    pub(crate) tracks: Vec<MuxedTrack>,
    pub(crate) title: Edit<String>,
    pub(crate) keep_chapters: bool,
    /// The files attached. The output holds them ahead of the kept
    /// attachments, as mkvmerge and the copy do
    pub(crate) attached: Vec<AddedAttachment>,
    /// The places of the input's attachments the output keeps
    pub(crate) kept_attachments: Vec<u64>,
    /// The most bytes of packets the mux holds of one read of a file, for
    /// the tracks of it that are shifted against each other, and for the
    /// frames a conversion gives back late. The job fails past it
    pub(crate) most_held_bytes: u64,
}

impl Mux {
    pub(crate) fn input(&self) -> &Path {
        self.sources.first().map_or(Path::new(""), Source::path)
    }

    /// The file of `source`, one of the job's sources by its place
    fn path_of(&self, source: usize) -> Option<&Path> {
        self.sources.get(source).map(Source::path)
    }

    fn reads_mp4(&self, source: usize) -> bool {
        self.sources.get(source).is_some_and(Source::is_mp4)
    }

    /// What ffmpeg's pipe of `source` takes, where ffmpeg reads the file
    fn remuxing(&self, source: usize) -> Option<&Remuxing> {
        self.sources.get(source).and_then(Source::remuxing)
    }

    fn reads_one_track_file(&self, source: usize) -> bool {
        (self.sources.get(source)).is_some_and(Source::holds_one_track)
    }

    /// The conversions of the tracks whose frames the mux changes
    pub(crate) fn converted(&self) -> impl Iterator<Item = &Conversion> {
        let conversions = self.tracks.iter().filter_map(|t| t.conversion.as_ref());

        conversions.filter(|conversion| conversion.changes_frames())
    }
}

/// A track that the output keeps
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MuxedTrack {
    /// The file it is read from, by its place among the job's sources
    pub(crate) source: usize,
    /// The TrackNumber of its entry in its file. The track_ID of an MP4
    /// file's track, and the stream's index in a file ffmpeg reads
    pub(crate) number: u64,
    /// The track as messages name it, such as `2` or `A0`
    pub(crate) label: String,
    /// The TrackUID the output gives it
    pub(crate) uid: u64,
    /// The TrackUID by which the tags, the chapters and the entries of its
    /// file name it. `None` for a track nothing there names: one that has
    /// no UID, has 0, or has the UID of an earlier kept track of its file
    pub(crate) named: Option<u64>,
    pub(crate) entry: EntryEdits,
    /// The correction of its times
    pub(crate) sync: Option<TrackSync>,
    /// Whether a reader of its own reads it, with the tracks of its file
    /// that share its sync, and not the one read of its file. The plan
    /// says so of a synced track whose new times lie further from where
    /// the file has its blocks than the mux holds packets for: a
    /// stretched one, and one that is shifted far
    pub(crate) alone: bool,
    /// The file its packets are also written to, as the output has them:
    /// the track's extraction, where the output's times or frames are not
    /// its file's
    pub(crate) tap: Option<PathBuf>,
    /// The pass its frames go through on their way to the output, ahead of
    /// its sync and its tap. The pass changes the frames alone. Each packet
    /// keeps its time, its duration and its flags. A pass without an intent
    /// leaves the frames as they are, and writes the metadata files it reads
    /// out of them
    pub(crate) conversion: Option<Conversion>,
}

impl MuxedTrack {
    /// Whether the plan drew the track's UID. It did for a track nothing
    /// names in its file, and for one whose UID an earlier track of the
    /// output has
    pub(crate) fn drawn(&self) -> bool {
        self.named != Some(self.uid)
    }
}

/// Why a mux wrote no file
#[derive(Debug, thiserror::Error)]
pub(crate) enum MuxError {
    #[error("the mux was cancelled")]
    Cancelled,
    #[error(transparent)]
    Io(io::Error),
    #[error("{0}")]
    Failed(String),
}

impl From<io::Error> for MuxError {
    fn from(error: io::Error) -> MuxError {
        match heard_a_cancel(&error) {
            true => MuxError::Cancelled,
            false => MuxError::Io(error),
        }
    }
}

impl From<muxkit::Error> for MuxError {
    fn from(error: muxkit::Error) -> MuxError {
        match error {
            muxkit::Error::Io(error) => error.into(),
            other => MuxError::Failed(other.to_string()),
        }
    }
}

impl<W> From<IntoInnerError<W>> for MuxError {
    fn from(error: IntoInnerError<W>) -> MuxError {
        error.into_error().into()
    }
}

/// Bytes of the input, read through the one handle its kept attachments
/// share. A handle each would run a file of a few hundred fonts into the
/// system's limit of open files
struct Part {
    file: Arc<Mutex<File>>,
    at: u64,
    end: u64,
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
struct Given {
    frames: u64,
    bytes: u64,
}

impl Given {
    fn add(&mut self, packet: &Packet<'_>) {
        let frames = packet.frames.iter().map(|frame| frame.len() as u64);
        let additions = packet.additions.iter().map(|(_, data)| data.len() as u64);

        self.frames += packet.frames.count() as u64;
        self.bytes += frames.chain(additions).sum::<u64>();
    }
}

/// Which read of its file gives a track's packets
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadBy {
    /// The one read of the file in its own order
    TheFile,
    /// A reader of the tracks of the file that have this sync
    Sync(TrackSync),
    /// A reader of the one track, which is named by its place among the
    /// output's tracks
    Track(usize),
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
struct Reader<'w, 'a, 'm> {
    file: Reading<'w, 'a, 'm>,
    /// The file it reads, by its place among the job's sources
    source: usize,
    /// Which of the file's tracks it reads
    read_by: ReadBy,
    /// Whether it goes by the file's cue points, and sees no block of
    /// another track
    by_cues: bool,
    lanes: Lanes,
    /// The passes of its converted tracks, and the packets that wait for
    /// their frames
    stage: ConversionStage,
    /// What the output takes of it next. `None` at its end
    turn: Option<Turn>,
}

/// What a reader reads
enum Reading<'w, 'a, 'm> {
    Matroska(Box<MatroskaFile<Watched<'w, 'a>>>),
    Mp4(Box<Mp4Track<'w, 'a, 'm>>),
    Piped(Box<PipedFile<'w, 'a>>),
    /// A file of one track, whose number is 0
    OneTrack(Box<dyn OneTrackFile + 'w>),
}

impl<'w, 'a> Reading<'w, 'a, '_> {
    fn matroska(&self) -> Option<&MatroskaFile<Watched<'w, 'a>>> {
        match self {
            Reading::Matroska(file) => Some(file.as_ref()),
            Reading::Mp4(_) | Reading::Piped(_) | Reading::OneTrack(_) => None,
        }
    }

    fn matroska_mut(&mut self) -> Option<&mut MatroskaFile<Watched<'w, 'a>>> {
        match self {
            Reading::Matroska(file) => Some(file.as_mut()),
            Reading::Mp4(_) | Reading::Piped(_) | Reading::OneTrack(_) => None,
        }
    }

    fn piped(&self) -> Option<&PipedFile<'w, 'a>> {
        match self {
            Reading::Piped(file) => Some(file.as_ref()),
            Reading::Matroska(_) | Reading::Mp4(_) | Reading::OneTrack(_) => None,
        }
    }

    /// The bytes of the file that is read
    fn file_length(&self) -> u64 {
        match self {
            Reading::Matroska(file) => file.len(),
            Reading::Mp4(track) => track.file_length(),
            Reading::Piped(file) => file.file_length(),
            Reading::OneTrack(file) => file.file_length(),
        }
    }

    /// Whether the read met a block before 0 that it did not look for. An
    /// MP4 track's times are moved to 0 ahead of its read, and the read of
    /// a pipe leaves out what its move puts before 0
    fn met_a_block_before_0(&self) -> bool {
        self.matroska()
            .is_some_and(MatroskaFile::met_a_block_before_0)
    }

    /// The time of the packet `next_packet` gives next, in the file's own
    /// count. `None` at the end. `source` is the file's place among the
    /// sources of `job`
    fn next_time(&mut self, job: &Mux, source: usize) -> Result<Option<Duration>, MuxError> {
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
        }
    }

    /// The number, in its file, of the track of the next packet
    fn next_track(&mut self, job: &Mux, source: usize) -> Result<Option<u64>, MuxError> {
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
        }
    }

    /// The next packet, with its track's number in its file
    fn next_packet(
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
        }
    }

    /// What the read met and went on from
    fn take_warnings(&mut self) -> Vec<String> {
        self.take_warnings_noting_frames_left_out().0
    }

    /// What the read met and went on from, and whether it left frames out
    /// past the file's start: where a Matroska file is cut short or
    /// damaged, or a bare stream ends inside a frame. An MP4 track that ends
    /// at a sample the file ends inside is not noted. A metadata file for
    /// such a track holds more entries than the track gives frames, which
    /// fails its pass
    fn take_warnings_noting_frames_left_out(&mut self) -> (Vec<String>, bool) {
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
        }
    }

    /// The frame rate of the header of an IVF file that is read, a
    /// numerator and a denominator
    fn ivf_rate(&self) -> Option<(u32, u32)> {
        match self {
            Reading::OneTrack(file) => file.ivf_rate(),
            Reading::Matroska(_) | Reading::Mp4(_) | Reading::Piped(_) => None,
        }
    }

    /// The frames of the file's track that the reader leaves out ahead of
    /// every frame it gives. A bare stream's leading pictures are such
    /// frames
    fn frames_left_out_at_its_start(&self) -> u64 {
        match self {
            Reading::OneTrack(file) => file.frames_left_out_at_its_start(),
            Reading::Matroska(_) | Reading::Mp4(_) | Reading::Piped(_) => 0,
        }
    }
}

/// The reader of the track at `place` among the tracks of `job`: its file,
/// and which read of the file
fn reader_of(job: &Mux, place: usize) -> (usize, ReadBy) {
    let track = &job.tracks[place];
    let read_by = match track.sync.filter(|_| track.alone) {
        _ if job.webm || job.reads_mp4(track.source) => ReadBy::Track(place),
        Some(sync) => ReadBy::Sync(sync),
        None => ReadBy::TheFile,
    };

    (track.source, read_by)
}

/// A track the output keeps, as the mux of its packets needs it
struct Kept<'a> {
    planned: &'a MuxedTrack,
    /// The reader that gives its packets, by its place among the readers
    reader: usize,
    /// Its lane among that reader's
    lane: usize,
    /// What makes its packets the output's, where it is synced
    synced: Option<SyncedPackets>,
    written: Written,
}

/// What the output has of a track, and what its packets are written with
struct Written {
    /// Its number in the output
    number: TrackNumber,
    /// The track as the job's messages name it
    label: String,
    /// Its entry as the output has it, but for what the muxer sets itself
    entry: TrackEntry,
    /// Whether its entry has yet to say what the BlockMores of BlockAddID 4
    /// hold. Those of a WebM file hold ITU-T T.35 metadata, HDR10+ for
    /// one, and its entries do not say so. A Matroska file's have to: a
    /// reader goes by "the BlockAddIDType that is located in the
    /// TrackEntry" (RFC 9559, 5.1.3.5.2.3), and ffmpeg passes over a
    /// BlockMore it finds no mapping for. mkvmerge adds the mapping with
    /// the first such BlockMore (`src/input/r_matroska.cpp:331-349`)
    unmapped_t35: bool,
    given: Given,
    tap: Option<Tap>,
}

impl Written {
    /// Writes `packet` of the track, and into the track's own file where
    /// it has one
    fn write<W: io::Write + Seek>(
        &mut self,
        muxer: &mut Muxer<W>,
        packet: &Packet<'_>,
    ) -> Result<(), MuxError> {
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
}

/// The job's input, which gives the output its title, its chapters, its
/// tags and its attachments
enum Input<'r, 'w, 'a, 'm> {
    /// A Matroska file that a reader of the job reads, or a file that
    /// ffmpeg reads for one
    OfAReader,
    /// A Matroska file no track of which is kept, opened for its head
    Alone(&'r mut MatroskaFile<Watched<'w, 'a>>),
    Mp4(&'m Movie),
    /// A file that ffmpeg reads, no track of which is kept. No ffmpeg
    /// reads it, and the output takes nothing of it. A bare ADTS file gives
    /// the output nothing beside its track either
    Unread,
}

/// What a job's output starts with
struct Start<'a> {
    head: Head,
    tracks: Vec<Kept<'a>>,
    /// Of what was left out
    warnings: Vec<String>,
}

/// `error` of a read of the file at `path`, an extra's, with the file
/// named. A job reads several files, and only the input goes without
/// saying
fn in_extra(error: MuxError, path: &Path) -> MuxError {
    let name = path.file_name().unwrap_or(path.as_os_str());
    let name = name.to_string_lossy();
    match error {
        MuxError::Cancelled => MuxError::Cancelled,
        MuxError::Io(error) => {
            MuxError::Io(io::Error::new(error.kind(), format!("{name}: {error}")))
        }
        MuxError::Failed(reason) => MuxError::Failed(format!("{name}: {reason}")),
    }
}

/// The error of a read of `source`, one of the sources of `job`
fn of_source(job: &Mux, source: usize, error: impl Into<MuxError>) -> MuxError {
    match job.path_of(source) {
        Some(path) if source > 0 => in_extra(error.into(), path),
        _ => error.into(),
    }
}

/// The error of a packet's read from `source`, with the track it names
/// named by the label the job has for it. The reader names a track by its
/// TrackNumber
fn of_packet(job: &Mux, source: usize, error: muxkit::Error) -> MuxError {
    match error {
        muxkit::Error::Track { number, reason } => {
            let of_file = |track: &&MuxedTrack| track.source == source && track.number == number;
            let track = job.tracks.iter().find(of_file);
            let label = track.map_or_else(|| number.to_string(), |t| t.label.clone());
            MuxError::Failed(format!("track {label} {reason}"))
        }
        other => of_source(job, source, other),
    }
}

/// What each reader of `job` reads: a file, and which of its tracks. Where
/// the turns of two readers come at one time, the first reader's goes
/// first.
///
/// The readers of the input come first, and of a file's readers the one of
/// the tracks that share its read. The others keep the order of their
/// tracks in the output. A WebM job has a reader a track, and they are in
/// the order of the output's tracks whatever files they read: of two blocks
/// at one time, the one of the earlier track goes first
fn read_by(job: &Mux) -> Vec<(usize, ReadBy)> {
    let mut readers: Vec<(usize, ReadBy)> = Vec::new();
    for reader in (0..job.tracks.len()).map(|place| reader_of(job, place)) {
        if !readers.contains(&reader) {
            readers.push(reader);
        }
    }
    if !job.webm {
        readers.sort_by_key(|(source, read_by)| (*source, *read_by != ReadBy::TheFile));
    }

    readers
}

/// `error` of a track's entry that the output does not take, with the
/// track named by the label the job has for it
fn of_entry(track: &MuxedTrack, error: muxkit::Error) -> MuxError {
    match error {
        muxkit::Error::Format(why) => MuxError::Failed(format!("track {}: {why}", track.label)),
        other => other.into(),
    }
}

/// What the tags, the chapters and the entries of `source` name its kept
/// tracks by, each with the TrackUID the output gives that track
fn named_tracks(job: &Mux, source: usize) -> Vec<(u64, u64)> {
    let of_source = job.tracks.iter().filter(|track| track.source == source);

    of_source
        .filter_map(|track| Some((track.named?, track.uid)))
        .collect()
}

/// What the head that `reader` read names the tracks of its file by, each
/// with the TrackUID the output gives that track. The head of ffmpeg's
/// stream names the tracks of that stream alone, by the UIDs ffmpeg gave
/// them
fn named_by(job: &Mux, reader: &Reader<'_, '_, '_>) -> Vec<(u64, u64)> {
    let Some(file) = reader.file.piped() else {
        return named_tracks(job, reader.source);
    };
    let of_source = job
        .tracks
        .iter()
        .filter(|track| track.source == reader.source);

    of_source
        .filter_map(|track| Some((file.uid_in_stream(track.number)?, track.uid)))
        .collect()
}

/// The head of `job`'s output, read from `readers`: the title, the kept
/// tracks' entries under the plan's edits, the input's chapters and tags
/// without what names a dropped track, the tags of each extra's kept
/// tracks, and the attachments. `input` is the job's input. `how` says
/// which files no reader goes through by the cue points
fn start<'a, 'w, 'p>(
    job: &'a Mux,
    readers: &mut [Reader<'w, 'p, '_>],
    input: Input<'_, 'w, 'p, '_>,
    how: &How,
) -> Result<Start<'a>, MuxError> {
    let mut warnings = Vec::new();
    let no_input = || MuxError::Failed("the job has no input".to_owned());
    // the input's title, and the scale of a Matroska input
    let (own_title, own_scale) = match &input {
        Input::Mp4(movie) => (movie.head.title.clone(), None),
        Input::Alone(file) => (file.info().title.clone(), Some(file.info().timestamp_scale)),
        Input::OfAReader => {
            let reader = readers.iter().find(|reader| reader.source == 0);
            match reader.map(|reader| &reader.file) {
                Some(Reading::Matroska(file)) => {
                    let info = file.info();
                    (info.title.clone(), Some(info.timestamp_scale))
                }
                // ffmpeg's stream counts in milliseconds, whatever the
                // file counts in
                Some(Reading::Piped(file)) => (file.info().title.clone(), None),
                Some(Reading::Mp4(_) | Reading::OneTrack(_)) | None => return Err(no_input()),
            }
        }
        Input::Unread => (None, None),
    };
    let mut options = MuxerOptions::new(crate::APP);
    let title = match &job.title {
        Edit::Keep => own_title,
        Edit::Set(title) => Some(title.clone()),
        Edit::Clear => None,
    };
    options.title = title.filter(|title| !title.is_empty());
    // a Matroska input's own scale, so that every time of its tracks
    // passes unchanged. An extra's times round to it. A WebM file counts
    // in milliseconds, and the times of a finer source round to them. The
    // output of any other input takes its scale by its tracks, as mkvmerge
    // gives it one
    if job.webm {
        options.doc_type = DocType::WebM;
    } else if let Some(scale) = own_scale.and_then(NonZeroU64::new) {
        options.timestamp_scale = TimestampScale::Nanos(scale);
    }
    let mut head = Head::new(options);

    // a track whose encodings the reader cannot undo stays as it is
    // stored. The plan warns of an encoding the probe names
    // (`Warning::KeptEncoded`), and of no other
    for reader in readers.iter_mut() {
        let read_by = (reader.source, reader.read_by);
        let Some(file) = reader.file.matroska_mut() else {
            continue;
        };
        let own: Vec<&MuxedTrack> = (job.tracks.iter().enumerate())
            .filter(|(place, _)| reader_of(job, *place) == read_by)
            .map(|(_, track)| track)
            .collect();
        let numbers: Vec<u64> = own.iter().map(|track| track.number).collect();
        file.read_tracks(&numbers);
        let mut as_stored = Vec::new();
        for (number, reason) in file.refused_encodings() {
            let planned = own.iter().find(|t| t.number == number);
            let Some(track) = planned else {
                continue;
            };
            as_stored.push(number);
            let mut entries = file.tracks().iter();
            let entry = entries.find(|e| e.number() == Some(number));
            let encodings = entry.and_then(|entry| entry.child(id::CONTENT_ENCODINGS));
            let encodings = encodings.and_then(|data| ContentEncoding::read_all(data).ok());
            let named = encodings.unwrap_or_default();
            let named = named
                .iter()
                .any(|e| unread_encoding(e.kind, e.algorithm).is_some());
            if !named {
                warnings.push(format!(
                    "track {} {reason}. The output holds it as it is stored",
                    track.label
                ));
            }
        }
        file.keep_encodings(&as_stored);

        // a reader of tracks by themselves goes straight to their blocks
        // where the file's cue points list each one
        if read_by.1 != ReadBy::TheFile && !how.walked.contains(&read_by.0) {
            let counted = own.iter().map(|track| {
                let mut entries = file.tracks().iter();
                let entry = entries.find(|entry| entry.number() == Some(track.number))?;
                Some((track.number, subtitle_blocks_counted(file, entry)?))
            });
            let counted: Option<Vec<(u64, u64)>> = counted.collect();
            if let Some(counted) = counted.filter(|counted| !counted.is_empty()) {
                let by_cues = file.read_by_cues(&counted);
                reader.by_cues = by_cues.map_err(|error| of_source(job, read_by.0, error))?;
            }
        }
    }

    let mut tracks = Vec::with_capacity(job.tracks.len());
    for (place, track) in job.tracks.iter().enumerate() {
        let of_track = |reader: &Reader| (reader.source, reader.read_by) == reader_of(job, place);
        let gone = || MuxError::Failed(format!("the source no longer has track {}", track.label));
        let place = readers.iter().position(of_track).ok_or_else(gone)?;
        let lane = readers[place].lanes.lane_of(track.sync);
        let reader = &readers[place];
        // a WebM file's entries do not say what the BlockMores of
        // BlockAddID 4 hold, and a reader of one does not ask
        let from_webm = reader.file.matroska().map(MatroskaFile::doc_type) == Some(DocType::WebM);
        let mut entry = match &reader.file {
            Reading::Matroska(file) => {
                let mut entries = file.tracks().iter();
                let entry = entries.find(|entry| entry.number() == Some(track.number));
                entry.cloned().ok_or_else(gone)?
            }
            Reading::Mp4(of_track) => of_track.entry().clone(),
            Reading::Piped(file) => file.entry(track.number).cloned().ok_or_else(gone)?,
            Reading::OneTrack(file) => file.entry().clone(),
        };
        // a converted track's packets hold the frames of its pass, under
        // the entry the conversion makes
        if let Some(conversion) = &track.conversion {
            let reader = &mut readers[place];
            let ahead = reader.file.frames_left_out_at_its_start();
            let converted = reader.stage.add_track(track, conversion, &entry, ahead);
            entry = converted.map_err(|error| of_source(job, track.source, error))?;
        }
        // the file of the track's packets holds them under the entry its
        // reader gives
        let tap = match &track.tap {
            Some(path) => {
                let ivf_rate = readers[place].file.ivf_rate();
                Some(Tap::open(path, &track.label, &entry, ivf_rate)?)
            }
            None => None,
        };

        for (flag, set) in &track.entry.flags {
            entry.set_flag(*flag, *set);
        }
        match &track.entry.name {
            Edit::Set(name) => entry.set_name(Some(name)),
            Edit::Clear => entry.set_name(None),
            Edit::Keep => {}
        }
        if let Some(language) = &track.entry.language {
            entry.set_language(language);
        }
        // a TrackOperation names tracks by their UIDs. One that names a
        // track the output has under another UID goes, as one that names
        // a dropped track does
        let under_their_own: Vec<u64> = (named_tracks(job, track.source).iter())
            .filter(|(named, given)| named == given)
            .map(|(named, _)| *named)
            .collect();
        entry.retain_operation_tracks(&under_their_own)?;
        // a stretch lengthens each frame, and so what a frame lasts where
        // its block does not say
        if let Some(sync) = track.sync.filter(|sync| sync.stretch.is_some())
            && let Some(default) = entry.default_duration()
        {
            let nanos = i128::try_from(default.as_nanos()).unwrap_or(i128::MAX);
            let stretched = u64::try_from(stretched_nanos(sync, nanos)).ok();
            entry.set_default_duration(stretched.map(Duration::from_nanos));
        }
        if track.drawn() {
            entry.set_uid(track.uid);
        }

        let number = head.add_track(entry.clone());
        let number = number.map_err(|error| of_entry(track, error))?;
        // verify expects the plan's UID of each track
        if head.track_uid(number) != Some(track.uid) {
            return Err(MuxError::Failed(format!(
                "track {} does not have the TrackUID it had when the job was planned",
                track.label
            )));
        }
        let unmapped_t35 = from_webm && !job.webm && !entry.maps_block_add_id(T35_BLOCK_ADD_ID);
        let codec_id = entry.child(id::CODEC_ID).unwrap_or_default();
        let vobsub = codec_id.strip_suffix(b"\0").unwrap_or(codec_id) == VOBSUB_CODEC_ID;
        let synced = track.sync.map(|sync| match vobsub {
            true => SyncedPackets::of_vobsub(sync),
            false => SyncedPackets::new(sync),
        });
        tracks.push(Kept {
            planned: track,
            reader: place,
            lane,
            synced,
            written: Written {
                number,
                label: track.label.clone(),
                unmapped_t35,
                entry,
                given: Given::default(),
                tap,
            },
        });
    }

    // an extra gives its tracks, and what else it holds stays behind. The
    // tags of its kept tracks come with them
    let mut tags_of_extras = Vec::new();
    for source in 1..job.sources.len() {
        let reader = readers.iter().find(|reader| reader.source == source);
        let file = reader.and_then(|reader| reader.file.matroska());
        if let Some(tags) = file.and_then(MatroskaFile::tags) {
            tags_of_extras.push((source, named_tracks(job, source), tags.clone()));
        }
    }
    // each read of a file by ffmpeg has the tags of its own tracks. The
    // first read of the input gives the input's tags, further down
    for (place, reader) in readers.iter().enumerate() {
        let first_of_input = reader.source == 0 && readers[..place].iter().all(|r| r.source != 0);
        let tags = reader.file.piped().and_then(PipedFile::tags);
        if let Some(tags) = tags.filter(|_| !first_of_input) {
            tags_of_extras.push((reader.source, named_by(job, reader), tags.clone()));
        }
    }

    // the chapters and the tags of an input that ffmpeg reads, which the
    // first read of it has ahead of its packets
    let of_input = readers.iter().find(|reader| reader.source == 0);
    let named_in_input = of_input.map(|reader| named_by(job, reader));
    let piped = of_input.and_then(|reader| reader.file.piped());
    let of_pipe = piped.map(|file| (file.chapters().cloned(), file.tags().cloned()));
    let (chapters_of_pipe, tags_of_pipe) = of_pipe.unwrap_or_default();
    let (mut input, movie) = match input {
        Input::Alone(file) => (Some(file), None),
        Input::Mp4(movie) => (None, Some(movie)),
        Input::OfAReader if piped.is_some() => (None, None),
        Input::OfAReader => {
            let reader = readers.iter_mut().find(|reader| reader.source == 0);
            let file = reader.and_then(|reader| reader.file.matroska_mut());
            (Some(file.ok_or_else(no_input)?), None)
        }
        Input::Unread => (None, None),
    };
    let kept_files = attachments(job, input.as_deref_mut(), &mut head, &mut warnings)?;
    if movie.is_some() {
        mp4::add_covers(&mut head, job.input(), &job.kept_attachments)?;
    }

    // what names a track names it by the UID it has in its file. A track
    // whose UID the output changes is named by the new one
    let named = named_in_input.unwrap_or_else(|| named_tracks(job, 0));
    let kept_uids: Vec<u64> = named.iter().map(|(named, _)| *named).collect();
    let changed = |named: &[(u64, u64)]| -> Vec<(u64, u64)> {
        let changed = named.iter().filter(|(named, given)| named != given);
        changed.copied().collect()
    };
    // chapters that do not read whole are left out, and so is each tag
    // that does not, as the reader leaves out what it cannot read beside
    // the clusters
    let of_movie = match movie.filter(|_| job.keep_chapters) {
        Some(movie) => {
            let mut file = BufReader::new(File::open(job.input())?);
            mp4::chapters_of(&movie.chapters(&mut file)?)?
        }
        None => None,
    };
    let of_file = input.as_deref().and_then(MatroskaFile::chapters);
    let of_file = of_file.or(chapters_of_pipe.as_ref());
    let chapters = of_file.filter(|_| job.keep_chapters).cloned().or(of_movie);
    if let Some(mut chapters) = chapters {
        let mut edit = || {
            chapters.retain_tracks(&kept_uids)?;
            for (from, to) in changed(&named) {
                chapters.retarget_track(from, to)?;
            }
            match job.webm {
                true => chapters.retain_webm_elements(),
                false => Ok(()),
            }
        };
        match edit() {
            Ok(()) if chapters.is_empty() => {}
            Ok(()) => head.set_chapters(chapters),
            Err(error) => warnings.push(format!(
                "the source's chapters do not read, and are left out: {error}"
            )),
        }
    }
    let of_movie = match movie {
        Some(movie) => mp4::tags_of(&movie.head)?,
        None => None,
    };
    let of_file = input.as_deref().and_then(MatroskaFile::tags);
    let tags = of_file.or(tags_of_pipe.as_ref()).or(of_movie.as_ref());
    let tags = tags.map(Tags::data).unwrap_or_default();
    for tag in children(tags).unwrap_or_default() {
        let edited = Tags::from_source(tag.bytes).and_then(|mut tag| {
            tag.retain_tracks(&kept_uids)?;
            if !job.keep_chapters {
                tag.remove_chapter_targets()?;
            }
            tag.retain_attachments(&kept_files)?;
            for (from, to) in changed(&named) {
                tag.retarget_track(from, to)?;
            }
            if job.webm {
                tag.retain_webm_elements()?;
            }
            Ok(tag)
        });
        match edited {
            Ok(tag) if tag.is_empty() => {}
            Ok(tag) => head.add_tags(&tag),
            Err(error) => warnings.push(format!(
                "a tag of the source does not read, and is left out: {error}"
            )),
        }
    }

    for (source, named, tags) in tags_of_extras {
        let uids: Vec<u64> = named.iter().map(|(named, _)| *named).collect();
        for tag in children(tags.data()).unwrap_or_default() {
            let of_tracks = Tags::from_source(tag.bytes).and_then(|tag| {
                let mut of_tracks = tag.of_tracks(&uids)?;
                for (from, to) in changed(&named) {
                    of_tracks.retarget_track(from, to)?;
                }
                if job.webm {
                    of_tracks.retain_webm_elements()?;
                }
                Ok(of_tracks)
            });
            match of_tracks {
                Ok(tag) if tag.is_empty() => {}
                Ok(tag) => head.add_tags(&tag),
                Err(error) => {
                    let file = job.sources[source].path().file_name().unwrap_or_default();
                    warnings.push(format!(
                        "a tag of {} does not read, and is left out: {error}",
                        file.to_string_lossy()
                    ));
                }
            }
        }
    }

    Ok(Start {
        head,
        tracks,
        warnings,
    })
}

/// A file to attach, opened
struct Attached<'a> {
    added: &'a AddedAttachment,
    file: File,
    length: u64,
    /// The bytes the file starts with, which tell its media type
    start: Vec<u8>,
    /// The FileUID of the kept attachment the file is over again
    twin: Option<u64>,
}

/// Adds the attachments of `job` to `head`: the attached files, then the
/// kept ones of the input in its order. Returns the FileUIDs of the
/// input's attachments that the output holds a file under.
///
/// Two rules are mkvmerge's, which wrote these files before:
///
/// - a kept attachment's legacy font media type takes its current name
///   (`src/input/r_matroska.cpp:923`);
/// - a kept attachment that is an attached file over again is stored
///   once, as the attached file. It is one that has the attached file's
///   name, no description as that has none, and its bytes. mkvmerge goes
///   by the size and looks at no byte, and it takes the path it was given
///   for the attached file's name, so its rule holds for a file attached
///   by its bare name alone (`src/merge/mkvmerge.cpp:1764`,
///   `src/merge/output_control.cpp:386-394`). Here the file that is
///   stored takes the kept attachment's FileUID, so that a tag of the
///   attachment still names it, where mkvmerge draws a new one.
fn attachments(
    job: &Mux,
    mut reader: Option<&mut MatroskaFile<Watched<'_, '_>>>,
    head: &mut Head,
    warnings: &mut Vec<String>,
) -> Result<Vec<u64>, MuxError> {
    let kept = |file: &&AttachedFile| job.kept_attachments.contains(&file.place);
    let of_input = reader.as_deref().map(MatroskaFile::attachments);
    let kept: Vec<AttachedFile> = (of_input.unwrap_or_default().iter())
        .filter(kept)
        // a probe lists no attachment without data
        .filter(|file| file.data.as_ref().is_some_and(|data| data.end > data.start))
        .cloned()
        .collect();
    let length_of = |file: &AttachedFile| file.data.as_ref().map_or(0, |d| d.end - d.start);
    let described =
        |file: &AttachedFile| file.description.as_deref().is_some_and(|d| !d.is_empty());

    let mut attached = Vec::with_capacity(job.attached.len());
    for added in &job.attached {
        let path = added.path.display();
        let named = |error: io::Error| io::Error::new(error.kind(), format!("{path}: {error}"));
        let mut file = File::open(&added.path).map_err(named)?;
        let length = file.metadata().map_err(named)?.len();
        // mkvmerge attaches no empty file, and a probe lists none
        if length == 0 {
            return Err(MuxError::Failed(format!("the file {path} is empty")));
        }
        let mut start = Vec::with_capacity(START_BYTES as usize);
        let read = (&mut file).take(START_BYTES).read_to_end(&mut start);
        read.map_err(named)?;

        // the kept attachment the file is over again, where no file
        // before it is that one
        let taken = |uid: Option<u64>| attached.iter().any(|a: &Attached| a.twin == uid);
        let alike = kept.iter().filter(|file| {
            let same_name = file.name.as_deref() == Some(added.name.as_str());
            same_name && length_of(file) == length && !described(file) && file.uid.is_some()
        });
        let mut twin = None;
        for file in alike.filter(|file| !taken(file.uid)) {
            let Some(reader) = reader.as_deref_mut() else {
                break;
            };
            let mut bytes = Vec::with_capacity(length as usize);
            reader.copy_attachment(file, &mut bytes)?;
            if std::fs::read(&added.path).map_err(named)? == bytes {
                twin = file.uid;
                break;
            }
        }
        attached.push(Attached {
            added,
            file,
            length,
            start,
            twin,
        });
    }

    let mut kept_files = Vec::new();
    let twins: Vec<u64> = attached.iter().filter_map(|a| a.twin).collect();
    for file in attached {
        let media_type = attachment_media_type(&file.added.path, &file.start);
        let uid = head.add_attachment(Attachment {
            name: file.added.name.clone(),
            media_type: media_type.to_owned(),
            description: None,
            uid: file.twin,
            data: AttachmentData::Stream {
                length: file.length,
                data: Box::new(Cursor::new(file.start).chain(file.file)),
            },
        })?;
        if file.twin == Some(uid) {
            kept_files.push(uid);
        }
    }

    let stored_already = |file: &&AttachedFile| file.uid.is_some_and(|uid| twins.contains(&uid));
    let mut rest = kept.iter().filter(|file| !stored_already(file)).peekable();
    if rest.peek().is_none() {
        return Ok(kept_files);
    }
    let source = Arc::new(Mutex::new(File::open(job.input())?));
    for file in rest {
        let Some(data) = file.data.clone() else {
            continue;
        };
        let name = file.name.clone().unwrap_or_default();
        let stated = file.media_type.as_deref().unwrap_or_default();
        let printable = stated.bytes().all(|byte| (0x20..=0x7E).contains(&byte));
        let media_type = match printable {
            true => font_media_type(stated),
            false => {
                warnings.push(format!(
                    "the attachment {name:?} has the media type {stated:?}, which no \
                     FileMediaType holds. It is written as {UNTOLD_MEDIA_TYPE}"
                ));
                UNTOLD_MEDIA_TYPE
            }
        };
        let part = Part {
            file: Arc::clone(&source),
            at: data.start,
            end: data.end,
        };
        let uid = head.add_attachment(Attachment {
            name,
            media_type: media_type.to_owned(),
            description: file.description.clone().filter(|d| !d.is_empty()),
            uid: file.uid,
            data: AttachmentData::Stream {
                length: data.end - data.start,
                data: Box::new(part),
            },
        })?;
        if file.uid == Some(uid) {
            kept_files.push(uid);
        }
    }

    Ok(kept_files)
}

/// Writes the output of `job`. Blocks until the file is written. Each read
/// of a source hears `cancel`, and tells `progress` the share of the
/// sources read. Returns the warnings of what the readers met in the
/// sources and went on from, such as an end that is cut off, and those of
/// the tracks' conversions.
///
/// A frame a reader cannot give, such as one of a zlib track that does
/// not inflate, fails the mux, and the message names the track. Leaving
/// the frame out would lose it without a word that anyone reads, and
/// mkvmerge wrote the file as far as that frame. The track can be dropped
pub(crate) fn mux(
    job: &Mux,
    ffmpeg: &ToolProgram,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, MuxError> {
    // a file with a block before 0 has every track moved later, as
    // mkvmerge moves it. Few files hold one, and the look for it reads the
    // head of each block of the first half minute, a film's first 200 MB.
    // So the file is written as one that holds none, and written again
    // from its start, with the look, once such a block shows.
    //
    // A file whose cue points lead a read to no block is written again
    // too, read cluster by cluster. Each pass that ends early tells the
    // next one more, so there is one for each source and two more at the
    // most
    //
    // The read of a source that ffmpeg reads waits on ffmpeg, which may
    // write nothing for long. A thread of its own kills ffmpeg at a cancel
    let children = KilledAtCancel::default();
    let (muxing, mux_ended) = mpsc::channel::<()>();
    let children = &children;
    thread::scope(|scope| {
        if job.sources.iter().any(|source| source.remuxing().is_some()) {
            scope.spawn(move || children.kill_at_cancel(cancel, &mux_ended));
        }
        // dropped when the mux ends, also by a panic. That ends the watcher
        let _muxing = muxing;
        let mut how = How::default();
        for _ in 0..job.sources.len() + 2 {
            match written(job, ffmpeg, children, progress, cancel, &how)? {
                Ended::Whole(warnings) => return Ok(warnings),
                Ended::AtABlockBefore0 => how.looked = true,
                Ended::AtACuePointAstray(source) => how.walked.push(source),
            }
        }

        Err(MuxError::Failed(
            "a source reads another way each time it is read".to_owned(),
        ))
    })
}

/// How a pass over the sources of a job reads them
#[derive(Debug, Default)]
struct How {
    /// Whether each file is looked at for a block before 0 ahead of its
    /// packets
    looked: bool,
    /// The files, by their places among the job's sources, that are read
    /// cluster by cluster whatever their cue points list
    walked: Vec<usize>,
}

/// What a pass over the sources of a job ended with
enum Ended {
    /// The output, whole. Its warnings
    Whole(Vec<String>),
    /// A block before 0, which the pass did not look for. The output holds
    /// what was written until then, at times that are not moved
    AtABlockBefore0,
    /// A cue point of this source that leads to no block of its track. The
    /// output holds what was written until then
    AtACuePointAstray(usize),
}

/// Writes the output of `job` in one pass over its sources, which reads
/// them as `how` says. `ffmpeg` reads the sources that neither of
/// remuxkit's readers reads. A cancel kills each ffmpeg that `children`
/// holds
fn written(
    job: &Mux,
    ffmpeg: &ToolProgram,
    children: &KilledAtCancel,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
    how: &How,
) -> Result<Ended, MuxError> {
    let read_by = read_by(job);
    let mut files = Vec::with_capacity(read_by.len());
    let mut len = 0u64;
    for (source, _) in &read_by {
        let opened = (job.path_of(*source))
            .ok_or_else(|| io::Error::other("a track names a source the job does not have"))
            .and_then(File::open)
            .and_then(|file| Ok((file.metadata()?.len(), file)));
        let (file_len, file) = opened.map_err(|error| of_source(job, *source, error))?;
        // a file that two readers read through counts twice
        len = len.saturating_add(file_len);
        // ffmpeg's write of a scratch file of it counts as one more read
        if job
            .remuxing(*source)
            .is_some_and(|remuxing| remuxing.scratch.is_some())
        {
            len = len.saturating_add(file_len);
        }
        files.push((file, file_len));
    }
    // the `moov` of each MP4 source, which its tracks' readers read by.
    // The input's is read whether a track of it is kept or not
    let mut movies: Vec<Option<Movie>> = Vec::with_capacity(job.sources.len());
    for (source, file) in job.sources.iter().enumerate() {
        let read = (source == 0 || read_by.iter().any(|(of, _)| *of == source)) && file.is_mp4();
        let movie = match read {
            true => {
                let opened = File::open(file.path()).map_err(Into::into);
                // the walk of the boxes seeks from one to the next, which
                // empties a buffer each time
                let movie = opened.and_then(|mut file| Ok(Movie::read(&mut file)?));
                Some(movie.map_err(|error: MuxError| of_source(job, source, error))?)
            }
            false => None,
        };
        movies.push(movie);
    }

    let watch = Watch::new(cancel, len, progress).killing(children);
    // the readers of each MP4 source's kept tracks, by the tracks' places
    // in the output
    let mut of_mp4: Vec<Option<Mp4Track>> = job.tracks.iter().map(|_| None).collect();
    for (source, movie) in movies.iter().enumerate() {
        let Some((movie, path)) = movie.as_ref().zip(job.path_of(source)) else {
            continue;
        };
        let kept = job.tracks.iter().enumerate();
        let kept: Vec<(usize, &MuxedTrack)> = kept.filter(|(_, t)| t.source == source).collect();
        let asked: Vec<Asked> = (kept.iter())
            .map(|(_, track)| Asked {
                number: track.number,
                label: &track.label,
            })
            .collect();
        let tracks = mp4::tracks_of(movie, path, &asked, &watch);
        let tracks = tracks.map_err(|error| of_source(job, source, error))?;
        for ((place, _), track) in kept.into_iter().zip(tracks) {
            of_mp4[place] = Some(track);
        }
    }

    // each reader buffers its own reads
    let mut readers = Vec::with_capacity(files.len());
    for ((file, file_len), (source, read_by)) in files.into_iter().zip(read_by) {
        let of_track = match read_by {
            ReadBy::Track(place) => of_mp4.get_mut(place).and_then(Option::take),
            ReadBy::TheFile | ReadBy::Sync(_) => None,
        };
        let reading = match (of_track, job.remuxing(source)) {
            (Some(track), _) => Reading::Mp4(Box::new(track)),
            (None, Some(remuxing)) => {
                let own = (job.tracks.iter().enumerate())
                    .filter(|(place, _)| reader_of(job, *place) == (source, read_by));
                let asked: Vec<AskedOfPipe> = own
                    .map(|(_, track)| AskedOfPipe {
                        stream: track.number,
                        label: &track.label,
                    })
                    .collect();
                // each read of the file writes a scratch file of its own
                let nth = readers
                    .iter()
                    .filter(|reader: &&Reader| reader.source == source)
                    .count();
                let scratch =
                    (remuxing.scratch.as_deref()).map(|scratch| scratch_of_read(scratch, nth));
                let text_copy = (remuxing.text_copy.as_ref()).map(|copy| copy.of_read(nth));
                let remuxing = &Remuxing {
                    scratch,
                    text_copy,
                    ..remuxing.clone()
                };
                let opened = PipedFile::open(ffmpeg, remuxing, &asked, file_len, &watch);
                let mut opened = opened.map_err(|error| of_source(job, source, error))?;
                opened.hold_at_most(job.most_held_bytes);
                Reading::Piped(Box::new(opened))
            }
            (None, None) => match job.sources.get(source) {
                Some(Source::Adts(_)) => {
                    let opened = AdtsTrack::open(file, file_len, &watch);
                    let opened = opened.map_err(|error| of_source(job, source, error))?;
                    Reading::OneTrack(Box::new(opened))
                }
                Some(Source::BareH264(_)) => {
                    let held = job.most_held_bytes;
                    let opened = open_bare_h264(file, file_len, &watch, held);
                    let opened = opened.map_err(|error| of_source(job, source, error))?;
                    Reading::OneTrack(Box::new(opened))
                }
                Some(Source::BareHevc(stream)) => {
                    let held = job.most_held_bytes;
                    let opened = open_bare_hevc(file, file_len, &watch, held, stream);
                    let opened = opened.map_err(|error| of_source(job, source, error))?;
                    Reading::OneTrack(Box::new(opened))
                }
                Some(Source::Ivf(ivf)) => {
                    let opened = IvfTrack::open(file, file_len, ivf, &watch);
                    let opened = opened.map_err(|error| of_source(job, source, error))?;
                    Reading::OneTrack(Box::new(opened))
                }
                _ => {
                    let opened = MatroskaFile::open(Watched::new(file, &watch));
                    let opened = opened.map_err(|error| of_source(job, source, error))?;
                    Reading::Matroska(Box::new(opened))
                }
            },
        };
        readers.push(Reader {
            file: reading,
            source,
            read_by,
            by_cues: false,
            lanes: Lanes::new(job.most_held_bytes),
            stage: ConversionStage::default(),
            turn: None,
        });
    }
    // the input gives the title, the chapters, the tags and the
    // attachments, whether a track of it is kept or not
    let of_a_reader = readers.iter().any(|reader| reader.source == 0);
    let piped = job.remuxing(0).is_some();
    let unread = job.reads_mp4(0) || piped || job.reads_one_track_file(0);
    let mut input_alone = match of_a_reader || unread {
        true => None,
        false => {
            let input = Watched::new(File::open(job.input())?, &watch);
            Some(MatroskaFile::open(input)?)
        }
    };
    let input = match (movies.first().and_then(Option::as_ref), &mut input_alone) {
        (Some(movie), _) => Input::Mp4(movie),
        (None, Some(file)) => Input::Alone(file),
        (None, None) if of_a_reader && !job.reads_one_track_file(0) => Input::OfAReader,
        (None, None) => Input::Unread,
    };
    let Start {
        head,
        mut tracks,
        mut warnings,
    } = start(job, &mut readers, input, how)?;
    drop(input_alone);
    // a reader that goes by the cue points sees no block of another track,
    // and so none before 0. A reader of its file that reads the clusters
    // meets such a block for it. Without one it looks ahead itself
    let walked: Vec<usize> = (readers.iter().filter(|reader| !reader.by_cues))
        .map(|reader| reader.source)
        .collect();
    for reader in &mut readers {
        let source = reader.source;
        let looks = how.looked || (reader.by_cues && !walked.contains(&source));
        let Some(file) = reader.file.matroska_mut() else {
            continue;
        };
        if looks {
            let moved = file.moved_by();
            moved.map_err(|error| of_source(job, source, error))?;
        } else {
            file.look_as_blocks_are_read();
        }
    }

    // a reader that goes by the cue points jumps from one block of its
    // tracks to the next, so its place says nothing of how far the mux has
    // come. The readers that read their files through tell that
    let read_through = readers.iter().filter(|reader| !reader.by_cues);
    let read_through: u64 = read_through.map(|reader| reader.file.file_length()).sum();
    if read_through > 0 {
        let by_cues = readers.iter().filter(|reader| reader.by_cues);
        for file in by_cues.filter_map(|reader| reader.file.matroska()) {
            file.get_ref().tell_nothing();
        }
        watch.reads_in_all(read_through);
    }

    let output = BufWriter::with_capacity(WRITE_BUFFER, File::create(&job.output)?);
    let mut muxer = Muxer::start(output, head)?;
    watch.telling.set(true);
    let merged = merge(job, &mut readers, &mut tracks, &mut muxer);
    // the read a cue point led astray fails. The file's blocks may be whole
    // all the same, so it is read again without its cue points
    let astray = |reader: &&Reader| {
        let file = reader.file.matroska();
        file.is_some_and(MatroskaFile::a_cue_point_led_astray)
    };
    if let Some(reader) = readers.iter().find(astray) {
        return Ok(Ended::AtACuePointAstray(reader.source));
    }
    if !merged? {
        return Ok(Ended::AtABlockBefore0);
    }

    for reader in &mut readers {
        warnings.extend(reader.stage.finish(job, reader.source)?);
        let mut met = reader.stage.take_reader_warnings();
        met.extend(reader.file.take_warnings());
        let named = |warning: String| match job.path_of(reader.source) {
            Some(path) if reader.source > 0 => {
                let name = path.file_name().unwrap_or(path.as_os_str());
                format!("{}: {warning}", name.to_string_lossy())
            }
            _ => warning,
        };
        for warning in met.into_iter().map(named) {
            // a file read twice says the same of itself twice
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }

    let finished = muxer.finish()?;
    finished.output.into_inner()?;
    // the statistics the output states are the muxer's own count. This
    // one is of what the readers gave
    let counted = finished.tracks.iter().map(|track| Given {
        frames: track.frames,
        bytes: track.bytes,
    });
    let mut taps = Vec::new();
    for (track, counted) in tracks.into_iter().zip(counted) {
        let given = track.written.given;
        if counted != given {
            return Err(MuxError::Failed(format!(
                "the source gave {} frames of {} bytes of track {}, and the output counts {} of \
                 {}",
                given.frames, given.bytes, track.planned.label, counted.frames, counted.bytes
            )));
        }
        taps.extend(track.written.tap);
    }
    for tap in taps {
        warnings.extend(tap.finish()?);
    }
    watch.tell_the_end();

    Ok(Ended::Whole(warnings))
}

/// Writes the packets of `tracks` that `readers` give into `muxer`, in the
/// order of their times. `false` once a reader meets a block before 0 that
/// it did not look for
fn merge<W: io::Write + Seek>(
    job: &Mux,
    readers: &mut [Reader<'_, '_, '_>],
    tracks: &mut [Kept<'_>],
    muxer: &mut Muxer<W>,
) -> Result<bool, MuxError> {
    for (place, reader) in readers.iter_mut().enumerate() {
        reader.turn = turn_of(job, place, reader, tracks)?;
    }
    loop {
        // the reader whose turn comes first. One file is written in its
        // own order, and several are merged by time
        let mut first: Option<(usize, i128)> = None;
        for (place, reader) in readers.iter().enumerate() {
            if let Some(turn) = &reader.turn
                && first.is_none_or(|(_, earliest)| turn.time() < earliest)
            {
                first = Some((place, turn.time()));
            }
        }
        let Some((place, _)) = first else {
            break;
        };

        let Reader {
            file,
            source,
            lanes,
            stage,
            turn,
            ..
        } = &mut readers[place];
        let source = *source;
        match turn.take() {
            Some(Turn::Queued { lane, .. }) => {
                if let Some(held) = lanes.take(lane) {
                    let track = &mut tracks[held.track];
                    track.written.write(muxer, &held.packet.as_packet())?;
                    lanes.give_back(held.packet);
                }
            }
            // the packet goes out as it is read, or waits in its lane for
            // a lane that holds nothing yet
            Some(read @ (Turn::Read { .. } | Turn::Hold { .. })) => {
                let next = stage.next_packet(file, lanes, job, source)?;
                // a file has few tracks, and a list of them is searched
                // faster than a map is
                let number = next.as_ref().map(|(number, _)| *number);
                let of_reader =
                    |track: &Kept| track.reader == place && Some(track.planned.number) == number;
                let index = tracks.iter().position(of_reader);
                if let (Some((_, packet)), Some(index)) = (next, index) {
                    let Kept {
                        planned,
                        lane,
                        synced,
                        written,
                        ..
                    } = &mut tracks[index];
                    let label = &planned.label;
                    let named = |why: String| MuxError::Failed(format!("track {label}: {why}"));
                    // a packet a sync puts before 0 is left out
                    let placed = match synced {
                        Some(synced) => synced.packet(&packet).map_err(named)?,
                        None => Some(packet),
                    };
                    // a lace that a sync cuts at 0 starts with its first
                    // frame that is kept, later than the turn it was read
                    // on. It waits in its lane for the turn of that time
                    let lands_after = |packet: &Packet<'_>, turn: i128| {
                        i128::try_from(packet.time.as_nanos()).is_ok_and(|lands| lands > turn)
                    };
                    let waits = match (&placed, read) {
                        (Some(_), Turn::Hold { .. }) => true,
                        (Some(packet), Turn::Read { time }) => lands_after(packet, time),
                        _ => false,
                    };
                    match placed {
                        Some(packet) if waits => {
                            let held = lanes.hold(*lane, index, &packet);
                            held.map_err(|why| of_source(job, source, MuxError::Failed(why)))?;
                        }
                        Some(packet) => written.write(muxer, &packet)?,
                        None => {}
                    }
                }
            }
            None => {}
        }
        let reader = &mut readers[place];
        if reader.file.met_a_block_before_0() {
            return Ok(false);
        }
        reader.turn = turn_of(job, place, reader, tracks)?;
    }

    // the block may be a dropped track's, behind the last packet given
    Ok(!readers.iter().any(|r| r.file.met_a_block_before_0()))
}

/// What the output takes next of `reader`, the reader at `place`: its next
/// packet, a packet one of its lanes holds, or nothing until more of it is
/// read. `None` at its end
fn turn_of(
    job: &Mux,
    place: usize,
    reader: &mut Reader<'_, '_, '_>,
    tracks: &[Kept],
) -> Result<Option<Turn>, MuxError> {
    let source = reader.source;
    let time = reader.stage.next_time(&mut reader.file, job, source)?;
    let number = reader.stage.next_track(&mut reader.file, job, source)?;
    let next = time.zip(number).map(|(time, number)| {
        let of_reader = |track: &&Kept| track.reader == place && track.planned.number == number;
        let lane = tracks.iter().find(of_reader).map_or(0, |track| track.lane);
        (lane, time)
    });

    Ok(reader.lanes.turn(next))
}

/// `mux` as a step of a job
pub(crate) fn run(job: &Mux, ffmpeg: &ToolProgram, sink: &Sink) -> Result<JobOutcome, JobError> {
    match mux(
        job,
        ffmpeg,
        &mut |share| sink.progress(share),
        sink.cancel(),
    ) {
        Ok(warnings) => Ok(job_outcome(warnings, sink)),
        Err(MuxError::Cancelled) => Err(JobError::Cancelled),
        Err(MuxError::Io(error)) => Err(JobError::MuxIo(error)),
        Err(error) => {
            let message = error.to_string();
            sink.error(message.clone());
            Err(JobError::Mux {
                errors: vec![message],
            })
        }
    }
}
