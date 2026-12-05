use std::num::NonZeroU64;
use std::path::PathBuf;

use muxkit::BlockAdditionMapping;

use super::avi_pictures::AviPicture;
use super::piped_clock::PipedClock;
use super::piped_sound::PipedSound;
use super::piped_subtitles::PipedSubtitles;
use super::piped_text_copy::TextCopy;

/// A file that neither of remuxkit's readers reads. ffmpeg reads it and
/// writes its kept tracks as a Matroska stream on a pipe
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remuxing {
    pub(crate) path: PathBuf,
    /// ffmpeg's options for the read of the file
    pub(crate) input_options: Vec<String>,
    /// The codec ffmpeg writes a stream of the file in, by the stream's
    /// index. A stream without one is written as the file has it
    pub(crate) codecs: Vec<(u64, &'static str)>,
    /// The bitstream filter ffmpeg puts each packet of a stream of the file
    /// through, by the stream's index. A stream without one goes through
    /// none
    pub(crate) filters: Vec<(u64, &'static str)>,
    /// The nanoseconds each time of the file is moved by
    pub(crate) moved_nanos: i64,
    /// The starts of the tracks that `moved_nanos` is taken from. The
    /// earliest of them is moved to 0. The read of a program stream moves
    /// them by the times written ahead of its clock
    pub(crate) moved_from: Vec<MovedFrom>,
    /// Where the file starts, in nanoseconds of its own times. ffmpeg's
    /// stream keeps the file's times
    pub(crate) starts_nanos: u64,
    /// Where the file ends, in nanoseconds of its own times. `None` where
    /// its length is not known. Its read tells how far it has come by it
    pub(crate) ends_nanos: Option<u64>,
    /// What the plan knows of each sound stream of the file that is kept or
    /// fed to an encode
    pub(crate) sound: Vec<PipedSound>,
    /// The kind of a file of subtitles, whose packets the output takes as
    /// mkvmerge writes them. `None` for a file of another kind
    pub(crate) subtitles: Option<PipedSubtitles>,
    /// The scratch Matroska file that ffmpeg writes the read's tracks to,
    /// where the pipe cannot carry them. ffmpeg's Matroska muxer writes
    /// AAC in ADTS only to an output it can seek back in
    pub(crate) scratch: Option<PathBuf>,
    /// The Dolby Vision record made of the first RPU of a stream whose
    /// RPUs the file declares no record of, by the stream's index
    pub(crate) dolby_vision: Vec<(u64, BlockAdditionMapping)>,
    /// The clock of the file's times
    pub(crate) clock: PipedClock,
    /// The picture streams of an AVI file, by their index, each with how
    /// the read takes it (`AviPictures`)
    pub(crate) avi_pictures: Vec<(u64, AviPicture)>,
    /// The copy of a text subtitle file that ffmpeg reads in place of the
    /// file. `None` where ffmpeg reads the file itself
    pub(crate) text_copy: Option<TextCopy>,
    /// Whether the file is a bare MPEG-1 or MPEG-2 video stream. The read
    /// times its frames by their headers (`PicturesTimedByHeaders`)
    pub(crate) bare_mpeg_video: bool,
    /// The packets that end in an Ogg file's pages, its header packets among
    /// them, as the probe counted them (`OggFacts::packets`). `None` for a
    /// file of another kind, and for one whose pages end no packet
    pub(crate) ogg_packets: Option<NonZeroU64>,
}

/// The start of a track that the move of a piped file is taken from
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MovedFrom {
    /// ffmpeg's name of the track's stream in a program stream: the `id`
    /// ffprobe prints. `None` where ffprobe prints none
    pub(crate) stream_id: Option<u32>,
    /// Where ffmpeg's read of the file as it is has the track's first
    /// packet, in whole milliseconds
    pub(crate) start_millis: i64,
    /// Where the clock of a program stream has the track's first packet, in
    /// whole milliseconds. `start_millis` lies a period of the clock later
    /// where libavformat took the packet's time so. `None` where ffprobe
    /// printed no ticks of 90 kHz
    pub(crate) start_millis_of_the_clock: Option<i64>,
}

/// The move of a read of a piped file that reads the fed track of an encode
/// alone (`Encoding::read_alone`). It takes the place of the file's move
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReadAlone {
    /// The nanoseconds each time of the file is moved by
    pub(crate) moved_nanos: i64,
    /// The start of the fed track, which `moved_nanos` is taken from
    pub(crate) moved_from: Vec<MovedFrom>,
}

/// A kept track of a piped file, as the reader of it is asked for it
pub(super) struct AskedOfPipe<'j> {
    /// The stream's index in the file
    pub(super) stream: u64,
    /// The track as the job's messages name it
    pub(super) label: &'j str,
}
