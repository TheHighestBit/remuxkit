use std::borrow::Cow;
use std::fmt;

/// A line of a SubRip file or a script that ffmpeg's reader reads unlike
/// mkvmerge's [measured: ffmpeg 8.1.3, mkvmerge v100]. remuxkit's muxer
/// writes what ffmpeg reads of the text
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct IrregularTextLine {
    /// The line's number, from 1. An LF, a CR LF and a CR alone each end a
    /// line, as a text editor counts lines
    pub number: u64,
    pub kind: IrregularLine,
}

/// What a line of a SubRip file or a script is that ffmpeg's reader reads
/// unlike mkvmerge's, and what the muxer's track makes of it.
///
/// ffmpeg reads a copy of a file with some such lines (`text_for_ffmpeg`).
/// The copy leaves out or cuts what ffmpeg would not read
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum IrregularLine {
    /// Text in UTF-16 without its byte order mark: four bytes in a row that
    /// are no NUL, each with a NUL after it. Neither reader reads such text
    Utf16WithoutItsMark,
    /// A NUL (U+0000). ffmpeg's reader of SubRip stops at it. Its reader of
    /// scripts ends a line at it, and stops at a NUL that starts a line.
    /// mkvmerge cuts the line at it [measured]. The copy leaves out each
    /// NUL of the file, and keeps the rest of its line
    Nul,
    /// A cue or an event with a number past a C `int` in its times. What
    /// ffmpeg reads of it depends on the C library: the bundle's ffmpeg on
    /// Windows takes the number less 2^32. The copy leaves the cue or the
    /// event out. `of` says what the file is
    TimePastAnInt { of: SubtitleText },
    /// A cue or an event that lasts 2^31 milliseconds or centiseconds or
    /// longer. ffmpeg holds the length in a C `int`, which such a length
    /// passes (`get_event_info`, `libavformat/srtdec.c`; `read_dialogue`,
    /// `libavformat/assdec.c`). The copy cuts the length to 2^31 - 1. `of`
    /// says what the file is
    LengthPastAnInt { of: SubtitleText },
    /// The first cue or event of a file of which the muxer would write
    /// none, or line 1 of a file that holds none. Verify fails on the empty
    /// track that the job would write. `of` says what the file is, and
    /// `why` why nothing of it is written
    NothingWritten {
        of: SubtitleText,
        why: WhyNothingIsWritten,
    },
    /// An event that ffmpeg reads in ASS's order of fields, where the
    /// `Format:` line of events ahead of it names another, and that the copy
    /// in ffmpeg's order does not rewrite. The event's fields would be
    /// exchanged
    EventFieldsExchanged,
    /// A `Format:` line of a script's events by which the copy in ffmpeg's
    /// order cannot be made (`ssa_script_in_ffmpegs_order`)
    FormatLineFfmpegCannotRead,
    /// An event ahead of every `Format:` line of a script whose events the
    /// copy in ffmpeg's order puts in order. mkvmerge fails on it
    EventAheadOfTheFormatLine,
    /// A line of a SubRip file where a cue's timing line belongs, which
    /// ffmpeg does not take for one. ffmpeg adds the cue's lines to the cue
    /// before it
    CueJoinedToTheOneBefore,
    /// A line that ffmpeg takes for a timing line, where mkvmerge takes a
    /// cue's text or the file's first cue's number. ffmpeg starts a cue
    /// there
    TimingLineOutOfPlace,
    /// A timing line whose times ffmpeg reads otherwise than mkvmerge, or
    /// one that mkvmerge does not read. The cue lies at ffmpeg's times
    TimingLineAtOtherTimes,
    /// A line of a SubRip file ahead of the first timing line that ffmpeg
    /// reads. ffmpeg leaves out every line ahead of that timing line
    TextAheadOfTheFirstCue,
    /// A cue's number that ffmpeg adds to the text of the cue before it:
    /// one that a line of blanks follows, or one with blanks after it that
    /// follows a cue without text. mkvmerge reads it as the cue's number
    /// [measured]
    NumberInTheCueBefore,
    /// A timing line whose end lies before its start. ffmpeg's cue lasts
    /// until the next cue starts
    CueEndsBeforeItStarts,
    /// A timing line whose end lies before its start, of a cue that no cue
    /// starts after. ffmpeg's cue has no length, and the muxer leaves out a
    /// cue of no length as mkvmerge does
    LastCueEndsBeforeItStarts,
    /// A timing line whose start lies before 0. The muxer leaves the cue
    /// out.
    ///
    /// ffmpeg's Matroska muxer writes a block's time in 16 bits after its
    /// cluster's time, which it holds at 0 or later
    /// (`mkv_write_packet_internal`, `libavformat/matroskaenc.c`). A start
    /// more than 32.768 s before 0 comes out at another time [measured: an
    /// event at -3600 s came out at 4.48 s]. The copy leaves out such a cue
    CueStartsBefore0,
    /// An event outside the `[Events]` section, or ahead of every `Format:`
    /// line of it. ffmpeg reads an event wherever it lies
    EventOutsideTheEvents,
    /// An event line that ffmpeg reads, and mkvmerge does not read or reads
    /// at other times: `Dialogue:` without a space after it, or times of
    /// another form
    EventReadByFfmpegAlone,
    /// An event line that mkvmerge reads and ffmpeg does not: `Dialogue: `
    /// in another case, an empty layer, no comma after the End, or times
    /// that ffmpeg does not read. ffmpeg keeps the line in the header
    EventNotReadByFfmpeg,
    /// A line that mkvmerge takes for the start of a section, and the
    /// muxer's reads of a script do not (`starts_a_named_section`)
    SectionLineOfAnotherForm,
    /// An event whose End lies before its Start. ffmpeg's event lasts until
    /// the next event starts
    EventEndsBeforeItStarts,
    /// An event whose End lies before its Start, and that no event starts
    /// after. ffmpeg's event has no length
    LastEventEndsBeforeItStarts,
    /// An event whose Start lies before 0. The muxer leaves the event out.
    /// The copy leaves out one that starts more than 32.768 s before 0
    /// (`CueStartsBefore0`)
    EventStartsBefore0,
}

impl IrregularLine {
    /// Whether the muxer's track of a file with such a line would be
    /// broken. A job that writes it is refused before it starts
    pub fn breaks_the_track(self) -> bool {
        matches!(
            self,
            IrregularLine::Utf16WithoutItsMark
                | IrregularLine::NothingWritten { .. }
                | IrregularLine::EventFieldsExchanged
                | IrregularLine::FormatLineFfmpegCannotRead
                | IrregularLine::EventAheadOfTheFormatLine
        )
    }

    /// The words that follow "has at line 7" of the line
    fn words(self) -> Cow<'static, str> {
        let words = match self {
            IrregularLine::NothingWritten { of, why } => return Cow::Owned(why.words(of)),
            IrregularLine::Utf16WithoutItsMark => {
                "text in UTF-16 without its byte order mark, a NUL byte beside each letter"
            }
            IrregularLine::Nul => "a NUL byte: each NUL byte of the file is left out",
            IrregularLine::TimePastAnInt {
                of: SubtitleText::SubRip,
            } => "a timing line with a time too large for ffmpeg to read: its cue is left out",
            IrregularLine::TimePastAnInt {
                of: SubtitleText::Script,
            } => "an event with a time too large for ffmpeg to read: it is left out",
            IrregularLine::LengthPastAnInt {
                of: SubtitleText::SubRip,
            } => {
                "a timing line of a cue too long for ffmpeg to read: the cue is cut to 24 days \
                 20 hours"
            }
            IrregularLine::LengthPastAnInt {
                of: SubtitleText::Script,
            } => "an event too long for ffmpeg to read: it is cut to 248 days 13 hours",
            IrregularLine::EventFieldsExchanged => {
                "an event whose fields ffmpeg would read in another order than its Format line \
                 names"
            }
            IrregularLine::FormatLineFfmpegCannotRead => {
                "a Format line whose fields cannot be put into the order ffmpeg reads them in"
            }
            IrregularLine::EventAheadOfTheFormatLine => {
                "an event ahead of the Format line of the [Events] section"
            }
            IrregularLine::CueJoinedToTheOneBefore => {
                "a cue whose timing line ffmpeg does not read: the cue is joined to the cue \
                 before it"
            }
            IrregularLine::TimingLineOutOfPlace => {
                "a timing line out of its place: ffmpeg starts a cue at it"
            }
            IrregularLine::TimingLineAtOtherTimes => {
                "a timing line of an irregular form: its cue is written at the times ffmpeg reads"
            }
            IrregularLine::TextAheadOfTheFirstCue => {
                "text ahead of the first timing line that ffmpeg reads: ffmpeg leaves it out"
            }
            IrregularLine::NumberInTheCueBefore => {
                "a cue number that ffmpeg writes into the text of the cue before it"
            }
            IrregularLine::CueEndsBeforeItStarts => {
                "a timing line that ends before it starts: its cue lasts until the next cue starts"
            }
            IrregularLine::LastCueEndsBeforeItStarts => {
                "a timing line that ends before it starts: its cue is left out"
            }
            IrregularLine::CueStartsBefore0 => {
                "a timing line that starts before 0: its cue is left out"
            }
            IrregularLine::EventOutsideTheEvents => {
                "an event outside the [Events] section or ahead of its Format line: ffmpeg reads \
                 it as an event"
            }
            IrregularLine::EventReadByFfmpegAlone => {
                "an event line of an irregular form: the event is written as ffmpeg reads it"
            }
            IrregularLine::EventNotReadByFfmpeg => {
                "an event line that ffmpeg does not read: the event is left out"
            }
            IrregularLine::SectionLineOfAnotherForm => {
                "a section line of an irregular form: it is read as a line of the section before \
                 it"
            }
            IrregularLine::EventEndsBeforeItStarts => {
                "an event that ends before it starts: it lasts until the next event starts"
            }
            IrregularLine::LastEventEndsBeforeItStarts => {
                "an event that ends before it starts: it is written with no length"
            }
            IrregularLine::EventStartsBefore0 => "an event that starts before 0: it is left out",
        };

        Cow::Borrowed(words)
    }
}

/// What a file of text subtitles is, as the words of its lines name it and
/// its subtitles
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum SubtitleText {
    /// A SubRip file, of cues
    SubRip,
    /// An SSA or ASS script, of events
    Script,
}

impl SubtitleText {
    /// The file, one of its subtitles and a subtitle, as the words name
    /// them
    fn nouns(self) -> (&'static str, &'static str, &'static str) {
        match self {
            SubtitleText::SubRip => ("a SubRip file", "a cue", "cue"),
            SubtitleText::Script => ("a script", "an event", "event"),
        }
    }
}

/// Why the muxer would write no cue of a SubRip file and no event of a
/// script
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum WhyNothingIsWritten {
    /// The file holds no cue or event that either reader reads
    NoneInTheFile,
    /// mkvmerge reads a cue or an event of the file, and ffmpeg reads none
    NoneReadByFfmpeg,
    /// Each cue or event that ffmpeg reads starts before 0, where the muxer
    /// leaves it out
    EachStartsBefore0,
    /// Each cue that ffmpeg reads ends where or before it starts, and no
    /// cue that starts later follows it. The muxer leaves out a cue of no
    /// length
    EachLastsNoTime,
    /// Each cue that ffmpeg reads holds no text but spaces and tabs
    EachHoldsNoText,
    /// Each cue or event has a time too large for ffmpeg to read, and the
    /// copy leaves it out (`IrregularLine::TimePastAnInt`)
    EachTimeTooLarge,
    /// Each cue or event is left out for one of the reasons above, and not
    /// each for one reason
    EachLeftOut,
}

impl WhyNothingIsWritten {
    /// The words that follow "has at line 7" of the line of a file of `of`
    fn words(self, of: SubtitleText) -> String {
        let (file, one, unit) = of.nouns();
        let every = |what: &str| {
            format!(
                "the first {unit} of {file} whose every {unit} {what}, so nothing of it would \
                 be written"
            )
        };

        match self {
            WhyNothingIsWritten::NoneInTheFile => {
                format!("the start of {file} without {one}, so nothing of it would be written")
            }
            WhyNothingIsWritten::NoneReadByFfmpeg => format!(
                "the first {unit} of {file} of which ffmpeg reads no {unit}, so nothing of it \
                 would be written"
            ),
            WhyNothingIsWritten::EachStartsBefore0 => every("starts before 0"),
            WhyNothingIsWritten::EachLastsNoTime => every("lasts no time"),
            WhyNothingIsWritten::EachHoldsNoText => every("holds no text"),
            WhyNothingIsWritten::EachTimeTooLarge => {
                every("has a time too large for ffmpeg to read")
            }
            WhyNothingIsWritten::EachLeftOut => every(
                "starts before 0, lasts no time, holds no text or has a time too large for ffmpeg \
                 to read",
            ),
        }
    }
}

impl fmt::Display for IrregularTextLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "has at line {} {}", self.number, self.kind.words())
    }
}
