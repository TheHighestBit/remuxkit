use std::io::{self, IntoInnerError};
use std::path::{Path, PathBuf};

use muxkit::{AddedAttachment, EntryEdits};

use super::encode::Encoding;
use super::{BareHevc, IvfFile, Remuxing};
use crate::backends::ffmpeg::fed_encode::EncodeFailure;
use crate::dovi::Conversion;
use crate::spec::{Edit, TrackSync};
use crate::watched::heard_a_cancel;

/// A file that the tracks of a mux are read from, by what reads it
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Source {
    Matroska(PathBuf),
    /// An MP4 file that remuxkit's MP4 reader reads
    Mp4(PathBuf),
    /// A file of another kind, which ffmpeg writes as Matroska on a pipe
    Remuxed(Box<Remuxing>),
    /// A bare ADTS file of AAC, which remuxkit's ADTS reader reads
    Adts(PathBuf),
    /// A bare H.264 stream, which remuxkit's framer reads
    BareH264(PathBuf),
    /// A bare HEVC stream, which remuxkit's framer reads
    BareHevc(BareHevc),
    /// An IVF file of AV1, which remuxkit's IVF reader reads
    Ivf(IvfFile),
    /// ffmpeg's encode of a track of an earlier source, on a pipe
    Encoded(Box<Encoding>),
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
            Source::Encoded(encoding) => &encoding.fed_path,
        }
    }

    pub(super) fn is_mp4(&self) -> bool {
        matches!(self, Source::Mp4(_))
    }

    pub(super) fn remuxing(&self) -> Option<&Remuxing> {
        match self {
            Source::Remuxed(remuxing) => Some(remuxing.as_ref()),
            Source::Matroska(_)
            | Source::Mp4(_)
            | Source::Adts(_)
            | Source::BareH264(_)
            | Source::BareHevc(_)
            | Source::Ivf(_)
            | Source::Encoded(_) => None,
        }
    }

    /// Whether the source is a file of one track that a reader of
    /// remuxkit's own reads
    pub(super) fn holds_one_track(&self) -> bool {
        match self {
            Source::Adts(_) | Source::BareH264(_) | Source::BareHevc(_) | Source::Ivf(_) => true,
            Source::Matroska(_) | Source::Mp4(_) | Source::Remuxed(_) | Source::Encoded(_) => false,
        }
    }
}

/// A new Matroska or WebM file of tracks of Matroska and MP4 files and of
/// files ffmpeg reads, each as its file has it or with its times corrected.
/// A track's frames may go through a conversion on their way
/// (`MuxedTrack::conversion`). An encoded track is ffmpeg's encode of a
/// track the mux reads and feeds to it (`Source::Encoded`)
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
    pub(super) fn path_of(&self, source: usize) -> Option<&Path> {
        self.sources.get(source).map(Source::path)
    }

    pub(super) fn reads_mp4(&self, source: usize) -> bool {
        self.sources.get(source).is_some_and(Source::is_mp4)
    }

    /// What ffmpeg's pipe of `source` takes, where ffmpeg reads the file
    pub(super) fn remuxing(&self, source: usize) -> Option<&Remuxing> {
        self.sources.get(source).and_then(Source::remuxing)
    }

    pub(super) fn reads_one_track_file(&self, source: usize) -> bool {
        (self.sources.get(source)).is_some_and(Source::holds_one_track)
    }

    /// The encode that is the source at `source`, where it is one
    pub(super) fn encoding(&self, source: usize) -> Option<&Encoding> {
        match self.sources.get(source) {
            Some(Source::Encoded(encoding)) => Some(encoding),
            _ => None,
        }
    }

    /// Whether the mux runs an encode
    pub(super) fn encodes(&self) -> bool {
        (0..self.sources.len()).any(|source| self.encoding(source).is_some())
    }

    /// Whether `track` is read from the file at `source`, as it is or
    /// through an encode its file feeds
    pub(super) fn takes_from(&self, track: &MuxedTrack, source: usize) -> bool {
        let fed = self
            .encoding(track.source)
            .map(|encoding| encoding.fed_source);

        track.source == source || fed == Some(source)
    }

    /// The conversions of the tracks whose frames the mux changes
    pub(crate) fn converted(&self) -> impl Iterator<Item = &Conversion> {
        let conversions = self.tracks.iter().filter_map(|t| t.conversion.as_ref());

        conversions.filter(|conversion| conversion.changes_frames())
    }

    /// The encodes the mux runs, in the order of their sources
    pub(crate) fn encodings(&self) -> impl Iterator<Item = &Encoding> {
        self.sources.iter().filter_map(|source| match source {
            Source::Encoded(encoding) => Some(&**encoding),
            Source::Matroska(_)
            | Source::Mp4(_)
            | Source::Remuxed(_)
            | Source::Adts(_)
            | Source::BareH264(_)
            | Source::BareHevc(_)
            | Source::Ivf(_) => None,
        })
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
    #[error("{}", .0.errors.join(": "))]
    Encode(EncodeFailure),
    /// Why the carry or the patch of an encode's frames cannot go on
    #[error("{0}")]
    Carry(String),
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
