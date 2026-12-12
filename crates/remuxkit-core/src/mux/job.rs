use std::io::{self, IntoInnerError};
use std::path::{Path, PathBuf};

use muxkit::{AddedAttachment, ChapterRow, Chapters, EntryEdits};

use super::encode::Encoding;
use super::{Baking, BareHevc, IvfFile, Remuxing, VpxIvfFile};
use crate::backends::ffmpeg::fed_encode::EncodeFailure;
use crate::dovi::Conversion;
use crate::spec::{Edit, TrackSync};
use crate::watched::heard_a_cancel;

/// What a mux writes of chapters
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MuxedChapters {
    /// The input's, as they are
    Keep,
    Drop,
    /// These rows, written over the input's chapters
    /// (`muxkit::Chapters::of_rows`)
    List(Vec<ChapterRow>),
    /// These Chapters, and nothing of the input's
    Element(Chapters),
}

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
    /// An IVF file of VP8 or VP9, which remuxkit's IVF reader reads
    VpxIvf(VpxIvfFile),
    /// ffmpeg's encode of a track of an earlier source, on a pipe
    Encoded(Box<Encoding>),
    /// A bake's encode of a track of an earlier source, which a step ahead
    /// of the mux wrote to a file
    Baked(Box<Baking>),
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
            Source::VpxIvf(vpx) => &vpx.path,
            Source::Encoded(encoding) => &encoding.fed_path,
            Source::Baked(baking) => baking.stream.path(),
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
            | Source::VpxIvf(_)
            | Source::Encoded(_)
            | Source::Baked(_) => None,
        }
    }

    /// Whether the source is a file of one track that a reader of
    /// remuxkit's own reads
    pub(super) fn holds_one_track(&self) -> bool {
        match self {
            Source::Adts(_)
            | Source::BareH264(_)
            | Source::BareHevc(_)
            | Source::Ivf(_)
            | Source::VpxIvf(_) => true,
            Source::Matroska(_)
            | Source::Mp4(_)
            | Source::Remuxed(_)
            | Source::Encoded(_)
            | Source::Baked(_) => false,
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
    pub(crate) chapters: MuxedChapters,
    /// The files attached. The output holds them ahead of the kept
    /// attachments, as mkvmerge does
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

    /// The bake whose stream is the source at `source`, where it is one
    pub(super) fn baking(&self, source: usize) -> Option<&Baking> {
        match self.sources.get(source) {
            Some(Source::Baked(baking)) => Some(baking),
            _ => None,
        }
    }

    /// The track that the encode or the bake at `source` is made of: its
    /// file, by its place among the job's sources, and its number there
    pub(super) fn made_of(&self, source: usize) -> Option<(usize, u64)> {
        match self.sources.get(source) {
            Some(Source::Encoded(encoding)) => Some((encoding.fed_source, encoding.fed_number)),
            Some(Source::Baked(baking)) => Some((baking.fed_source, baking.fed_number)),
            _ => None,
        }
    }

    /// `made_of` where the mux reads that track: the track an encode is
    /// fed, or the track whose metadata a bake's carry takes. A bake
    /// without a carry has its track left unread
    pub(super) fn fed_of(&self, source: usize) -> Option<(usize, u64)> {
        match self.sources.get(source) {
            Some(Source::Baked(baking)) if baking.carry.is_none() => None,
            _ => self.made_of(source),
        }
    }

    /// The numbers of the tracks of file `source` whose starts the move of
    /// an MP4 file counts, as the plain remux of the output's tracks counts
    /// them. They are each track the output keeps of the file, each track
    /// the file feeds to an encode that the output keeps, and each track a
    /// bake read. A track fed to an encode that is only extracted counts in
    /// no move
    pub(crate) fn numbers_in_the_move(&self, source: usize) -> Vec<u64> {
        let kept = (self.tracks.iter())
            .filter(|track| track.source == source)
            .map(|track| track.number);
        let kept_made = |made: usize| {
            let kept = self.tracks.iter().any(|track| track.source == made);
            kept || self.baking(made).is_some()
        };
        let made = (0..self.sources.len()).filter_map(|made| {
            let (made_of, number) = self.made_of(made)?;
            (made_of == source && kept_made(made)).then_some(number)
        });
        let mut numbers: Vec<u64> = kept.chain(made).collect();
        numbers.sort_unstable();
        numbers.dedup();

        numbers
    }

    /// How a message names the track that the encode or the bake at
    /// `source` is made of: `video #0`. Empty for any other source
    pub(super) fn label_of_made(&self, source: usize) -> &str {
        match self.sources.get(source) {
            Some(Source::Encoded(encoding)) => &encoding.run.label,
            Some(Source::Baked(baking)) => &baking.label,
            _ => "",
        }
    }

    /// The line the output holds as the tag `ENCODER_SETTINGS` of `track`,
    /// where the track is an encode's or a bake's and has one
    pub(super) fn settings_tag(&self, track: &MuxedTrack) -> Option<&str> {
        match self.sources.get(track.source) {
            Some(Source::Encoded(encoding)) => encoding.settings_tag.as_deref(),
            Some(Source::Baked(baking)) => baking.settings_tag.as_deref(),
            _ => None,
        }
    }

    /// Whether `track` is read from the file at `source`, as it is or
    /// through an encode or a bake of a track of that file
    pub(super) fn takes_from(&self, track: &MuxedTrack, source: usize) -> bool {
        let made_of = self.made_of(track.source).map(|(made_of, _)| made_of);

        track.source == source || made_of == Some(source)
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
            | Source::Ivf(_)
            | Source::VpxIvf(_)
            | Source::Baked(_) => None,
        })
    }

    /// The bakes whose streams the mux reads, in the order of their sources
    pub(crate) fn bakings(&self) -> impl Iterator<Item = &Baking> {
        self.sources.iter().filter_map(|source| match source {
            Source::Baked(baking) => Some(&**baking),
            Source::Matroska(_)
            | Source::Mp4(_)
            | Source::Remuxed(_)
            | Source::Adts(_)
            | Source::BareH264(_)
            | Source::BareHevc(_)
            | Source::Ivf(_)
            | Source::VpxIvf(_)
            | Source::Encoded(_) => None,
        })
    }

    /// What the mux does beside the remux. A mux that converts a track is
    /// that track's pass. A pass that only reads the metadata out of a
    /// track converts nothing. A mux that encodes and converts nothing is
    /// the encode. So is a mux that carries onto a baked track or patches
    /// its frames
    pub(crate) fn work(&self) -> MuxWork {
        if self.converted().next().is_some() {
            let carries = self.encodings().filter_map(|e| e.carry.as_ref());
            let baked = self.bakings().filter_map(|b| b.carry.as_ref());
            let converted = self.converted().map(|c| c.injects);
            let carried = carries.chain(baked).map(|c| c.injects);
            return MuxWork::Pass {
                injects: converted.chain(carried).all(|injects| injects),
            };
        }

        let changes_a_bake = (self.bakings())
            .any(|baking| baking.carry.is_some() || baking.gpu_stream_patch.is_some());
        match self.encodings().next().is_some() || changes_a_bake {
            true => MuxWork::Encode,
            false => MuxWork::Remux,
        }
    }
}

/// What a mux does beside the remux, which titles its step
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MuxWork {
    /// A pass over the frames' metadata. It `injects` where every track it
    /// passes over only takes metadata it lacks
    Pass {
        injects: bool,
    },
    Encode,
    Remux,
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
    /// A times file that does not read, or that lists another count of
    /// frames than its stream holds
    #[error("{0}")]
    FrameTimes(String),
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
