//! SubRip files with a line that ffmpeg's reader reads unlike mkvmerge's,
//! taken through the probe, the plan and the mux. remuxkit's muxer writes
//! what ffmpeg reads, with a warning that names the line. A line that
//! would break the track refuses the job before it starts. What each
//! reader makes of each line was measured with ffmpeg 8.1.3 and mkvmerge
//! v100, and each expected cue is worked out from the text by ffmpeg's
//! reading (`IrregularLine`). A file that the copy which ffmpeg reads
//! changes is written as the same file fixed by hand
//! (`assert_written_as_fixed`)

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::MatroskaFile;

use super::graph::anchor;
use super::{Step, compile};
use crate::mux::Mux;
use crate::plan::PlanContext;
use crate::probe::{self, IrregularLine, IrregularTextLine, SubtitleText, WhyNothingIsWritten};
use crate::spec::{RemuxSpec, SpecError, TrackRef};
use crate::testing::{self, dev_tools, plan_context, probed};
use crate::warnings::{Warning, warnings};

/// Three cues in UTF-8. The third holds a letter beyond ASCII
const CUES: &str = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst line\r\n\r\n\
                    2\r\n00:00:03,000 --> 00:00:04,500\r\nsecond\r\nline two\r\n\r\n\
                    3\r\n00:00:05,000 --> 00:00:06,000\r\nthird caf\u{E9}\r\n";

/// A block of the output: its time and how long it lasts, in milliseconds,
/// and its text
pub(super) type Block = (u64, Option<u64>, String);

pub(super) fn block(at: u64, lasts: u64, text: &str) -> Block {
    (at, Some(lasts), text.to_owned())
}

/// The cues of `CUES`, as mkvmerge writes them
fn cue(number: usize) -> Block {
    match number {
        1 => block(1000, 1000, "first line"),
        2 => block(3000, 1500, "second\r\nline two"),
        _ => block(5000, 1000, "third caf\u{E9}"),
    }
}

/// `text` in UTF-16 behind its byte order mark, little-endian
pub(super) fn utf16(text: &str) -> Vec<u8> {
    let units = text.encode_utf16().flat_map(u16::to_le_bytes);

    [0xFF, 0xFE].into_iter().chain(units).collect()
}

/// `text`, whose characters are each one of Latin-1, in Windows-1252, which
/// writes such a character as its code point. A letter beyond ASCII makes
/// it no valid UTF-8
pub(super) fn windows_1252(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap())
        .collect()
}

/// `text` in UTF-8, in UTF-16 and in Windows-1252
pub(super) fn each_encoding(text: &str) -> [Vec<u8>; 3] {
    [text.as_bytes().to_vec(), utf16(text), windows_1252(text)]
}

/// What came of the job that keeps every track of a file of `bytes`, named
/// `name`
#[derive(Debug)]
pub(super) struct Outcome {
    /// What the probe found
    pub(super) found: Option<IrregularTextLine>,
    /// The plan's warnings of the file's lines
    pub(super) warned: Vec<Warning>,
    /// The refusals of the job
    pub(super) refused: Vec<SpecError>,
    /// The blocks the muxer wrote, where the job was not refused, and the
    /// warnings of the mux
    pub(super) written: Option<(Vec<Block>, Vec<String>)>,
}

/// The mux that the plan of `spec` over `context` has
fn planned(spec: &RemuxSpec, context: &PlanContext) -> Mux {
    let graph = compile(spec, context, anchor(spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    mux.expect("the muxer writes the output")
}

/// The blocks of the output of `mux`
fn blocks(mux: &Mux) -> Vec<Block> {
    let mut file = MatroskaFile::open(std::fs::File::open(&mux.output).unwrap()).unwrap();
    let millis = |time: Duration| u64::try_from(time.as_millis()).unwrap();
    let mut out = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        let text = packet.frames.iter().collect::<Vec<_>>().concat();
        let text = String::from_utf8(text).unwrap();
        out.push((millis(packet.time), packet.duration.map(millis), text));
    }

    out
}

/// The job of the file `name` of `bytes`, run where it is not refused
pub(super) fn outcome_of(name: &str, bytes: &[u8]) -> Outcome {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    std::fs::write(&path, bytes).unwrap();
    let probe = probed(&path);
    let spec = RemuxSpec::keeping_all(&probe, &path, dir.path().join("out.mkv"));
    let context = PlanContext {
        sources: vec![probe.clone()],
        ..plan_context(&probe)
    };
    let of_lines = |warning: &Warning| matches!(warning, Warning::IrregularTextLine { .. });
    let warned = warnings(&spec, &context).into_iter().filter(of_lines);
    let refused = spec.validate(&context).err().unwrap_or_default();
    let written = refused.is_empty().then(|| {
        let mux = planned(&spec, &context);
        let cancel = AtomicBool::new(false);
        let warned = crate::mux::mux(&mux, &testing::ffmpeg(), &mut |_| {}, &cancel).unwrap();
        (blocks(&mux), warned)
    });

    Outcome {
        found: probe.container.irregular_text_line,
        warned: warned.collect(),
        refused,
        written,
    }
}

/// The line `number` of what `kind` names
pub(super) const fn line(number: u64, kind: IrregularLine) -> IrregularTextLine {
    IrregularTextLine { number, kind }
}

/// Asserts that the job of the file `name` of each of `files` writes
/// `blocks`, and warns of `line`. The mux warns of `left_out` packets
/// before 0
pub(super) fn assert_written(
    name: &str,
    files: &[Vec<u8>],
    found: IrregularTextLine,
    (written, left_out): (&[Block], u64),
) {
    for bytes in files {
        let outcome = outcome_of(name, bytes);
        let warned = Warning::IrregularTextLine {
            track: TrackRef::new(0, 0),
            file: name.to_owned(),
            line: found,
        };
        assert_eq!(outcome.found, Some(found), "{name}");
        assert_eq!(outcome.warned, [warned], "{name}");
        assert_eq!(outcome.refused, [], "{name}");
        let (blocks, mux_warned) = outcome.written.unwrap();
        assert_eq!(blocks, written, "{name}");
        let packets = match left_out {
            0 => Vec::new(),
            1 => vec!["track 0: 1 packet before the output's start left out".to_owned()],
            count => vec![format!(
                "track 0: {count} packets before the output's start left out"
            )],
        };
        assert_eq!(mux_warned, packets, "{name}");
    }
}

/// Asserts that the job of the file `name` of `with`, in each encoding,
/// warns of `found`, and writes the blocks of the job of `fixed`, the file
/// fixed by hand, in that encoding. Those blocks are `blocks`, and the job
/// of `fixed` warns of nothing
pub(super) fn assert_written_as_fixed(
    name: &str,
    with: &str,
    fixed: &str,
    found: IrregularTextLine,
    blocks: &[Block],
) {
    for (with, fixed) in each_encoding(with).into_iter().zip(each_encoding(fixed)) {
        let outcome = outcome_of(name, &fixed);
        assert_eq!((outcome.found, outcome.warned), (None, vec![]), "{name}");
        let (fixed_blocks, _) = outcome.written.unwrap();
        assert_eq!(fixed_blocks, blocks, "{name}");

        assert_written(name, &[with], found, (&fixed_blocks, 0));
    }
}

/// Asserts that the job of the file `name` of each of `files` is refused
/// before it starts, by `found`, and warns of nothing
pub(super) fn assert_refused(name: &str, files: &[Vec<u8>], found: IrregularTextLine) {
    for bytes in files {
        let outcome = outcome_of(name, bytes);
        assert_eq!(outcome.found, Some(found), "{name}");
        assert_eq!(outcome.warned, [], "{name}");
        let [SpecError::BrokenSubtitleText { path, line }] = &outcome.refused[..] else {
            panic!("{:?}", outcome.refused);
        };
        assert_eq!(path.file_name().unwrap(), Path::new(name), "{name}");
        assert_eq!(*line, found, "{name}");
    }
}

/// A file that both readers read alike goes to the muxer without a
/// warning, in each encoding
#[test]
fn a_subrip_file_read_alike_is_written_without_a_warning() {
    for bytes in each_encoding(CUES) {
        let outcome = outcome_of("in.srt", &bytes);
        assert_eq!(outcome.found, None);
        assert_eq!(outcome.warned, []);
        assert_eq!(outcome.written.unwrap().0, [cue(1), cue(2), cue(3)]);
    }
}

/// ffmpeg's reader of SubRip stops at a NUL, and loses every cue after it.
/// mkvmerge cuts the cue at it, and reads on [measured]. The copy that
/// ffmpeg reads leaves out each NUL, and the file is written as the file
/// without them
#[test]
fn a_nul_in_a_subrip_file_is_left_out() {
    let with = CUES.replace("second", "sec\0ond");
    let found = line(7, IrregularLine::Nul);
    let blocks = [cue(1), cue(2), cue(3)];
    assert_written_as_fixed("in.srt", &with, CUES, found, &blocks);

    let in_the_timing_line = CUES.replace("00:00:03,000", "00:00:0\u{0}3,000");
    let found = line(6, IrregularLine::Nul);
    assert_written_as_fixed("in.srt", &in_the_timing_line, CUES, found, &blocks);
}

/// ffmpeg 8.1.3 on Windows scans a number past an `int` as the number less
/// 2^32, and writes the cue out of its place [measured]. Another C library
/// reads it otherwise. The copy that ffmpeg reads leaves the cue out, from
/// its number to the next cue's, and the file is written as the file
/// without it. A cue without a number goes from its timing line
#[test]
fn a_cue_with_a_time_past_an_int_is_left_out() {
    let found = line(
        6,
        IrregularLine::TimePastAnInt {
            of: SubtitleText::SubRip,
        },
    );
    let with = CUES.replace(
        "00:00:03,000 --> 00:00:04,500",
        "00:00:3000000000,000 --> 00:00:3000000001,000",
    );
    let fixed = CUES.replace(
        "2\r\n00:00:03,000 --> 00:00:04,500\r\nsecond\r\nline two\r\n\r\n",
        "",
    );
    assert_written_as_fixed("in.srt", &with, &fixed, found, &[cue(1), cue(3)]);

    let joined = CUES.replace(
        "line two\r\n",
        "line two\r\n00:00:3000000000,000 --> 00:00:3000000001,000\r\nfar\r\n",
    );
    let found = line(
        9,
        IrregularLine::TimePastAnInt {
            of: SubtitleText::SubRip,
        },
    );
    let blocks = [cue(1), cue(2), cue(3)];
    assert_written_as_fixed("in.srt", &joined, CUES, found, &blocks);
}

/// ffmpeg holds a cue's length in a C `int` of milliseconds. A length of
/// 2^31 ms or more passes it: ffmpeg's cue ends before it starts, and lasts
/// until the next cue or no time [measured]. ffmpeg's own SubRip writer
/// ends an open-ended last cue 2^32 - 40 ms after its start. The copy that
/// ffmpeg reads cuts the length to 2^31 - 1 ms, and the file is written as
/// the file with that end
#[test]
fn a_cue_too_long_for_ffmpeg_is_cut_to_the_longest_length_it_reads() {
    let found = |number| {
        line(
            number,
            IrregularLine::LengthPastAnInt {
                of: SubtitleText::SubRip,
            },
        )
    };
    let with = CUES.replace("00:00:04,500", "596:31:26,648");
    let fixed = CUES.replace("00:00:04,500", "596:31:26,647");
    let long = block(3000, 2_147_483_647, "second\r\nline two");
    let blocks = [cue(1), long, cue(3)];
    assert_written_as_fixed("in.srt", &with, &fixed, found(6), &blocks);

    let open_ended = CUES.replace("00:00:06,000", "1193:02:52,256");
    let fixed = CUES.replace("00:00:06,000", "596:31:28,647");
    let last = block(5000, 2_147_483_647, "third caf\u{E9}");
    let blocks = [cue(1), cue(2), last];
    assert_written_as_fixed("in.srt", &open_ended, &fixed, found(11), &blocks);
}

/// ffmpeg passes over an empty line alone. It adds a cue's number to the
/// text of the cue before where a line of blanks follows the number, and
/// where the number has blanks after it and the cue before has no text.
/// mkvmerge reads each as the number [measured]. The cue is written as
/// ffmpeg reads it, with a warning
#[test]
fn a_cue_number_that_ffmpeg_reads_as_text_goes_into_the_cue_before() {
    let found = line(5, IrregularLine::NumberInTheCueBefore);
    let blank_after = CUES.replace("2\r\n00:00:03", "2\r\n \r\n00:00:03");
    let first = block(1000, 1000, "first line\r\n2");
    let blocks = [first, cue(2), cue(3)];
    assert_written("in.srt", &each_encoding(&blank_after), found, (&blocks, 0));

    let empty = CUES.replace("second\r\nline two\r\n", "");
    let spaced = empty.replace("\r\n3\r\n", "\r\n3 \r\n");
    let found = line(8, IrregularLine::NumberInTheCueBefore);
    let blocks = [cue(1), block(3000, 1500, "3"), cue(3)];
    assert_written("in.srt", &each_encoding(&spaced), found, (&blocks, 0));
}

/// A cue that starts at 0 is written without a warning [measured]
#[test]
fn a_cue_that_starts_at_0_is_written_without_a_warning() {
    let at_0 = CUES.replace(
        "00:00:01,000 --> 00:00:02,000",
        "00:00:00,000 --> 00:00:02,000",
    );

    let outcome = outcome_of("in.srt", at_0.as_bytes());

    assert_eq!((outcome.found, outcome.warned), (None, vec![]));
    let blocks = [block(0, 2000, "first line"), cue(2), cue(3)];
    assert_eq!(outcome.written.unwrap().0, blocks);
}

/// ffmpeg takes `00:00:03,000 -> 00:00:04,500` for text of the cue before,
/// and so are the cue's number and text. mkvmerge takes it for a timing
/// line [measured]. So does a line that neither reads, where mkvmerge stops
#[test]
fn a_cue_whose_timing_line_ffmpeg_does_not_read_is_joined_to_the_cue_before() {
    for (timing, encodings) in [("->", 3), ("--->", 1), (">", 1)] {
        let line_6 = format!("00:00:03,000 {timing} 00:00:04,500");
        let with = CUES.replace("00:00:03,000 --> 00:00:04,500", &line_6);
        let joined = format!("first line\r\n2\r\n{line_6}\r\nsecond\r\nline two");
        let files = &each_encoding(&with)[..encodings];

        let found = line(6, IrregularLine::CueJoinedToTheOneBefore);
        let blocks = [block(1000, 1000, &joined), cue(3)];
        assert_written("in.srt", files, found, (&blocks, 0));
    }
}

/// mkvmerge stops where a number after a blank line has no timing line
/// after it. ffmpeg adds the number and the lines after it to the cue
/// before [measured]. The last cue takes a number at the file's end
#[test]
fn a_number_without_a_timing_line_is_joined_to_the_cue_before() {
    let in_the_middle = CUES.replace("line two\r\n\r\n", "line two\r\n\r\n42\r\nmore\r\n\r\n");
    let found = line(11, IrregularLine::CueJoinedToTheOneBefore);
    let joined = block(3000, 1500, "second\r\nline two\r\n42\r\nmore");
    let blocks = [cue(1), joined, cue(3)];
    assert_written("in.srt", &[in_the_middle.into_bytes()], found, (&blocks, 0));

    let at_the_end = format!("{CUES}\r\n4\r\n");
    let found = line(14, IrregularLine::CueJoinedToTheOneBefore);
    let blocks = [cue(1), cue(2), block(5000, 1000, "third caf\u{E9}\r\n4")];
    assert_written("in.srt", &[at_the_end.into_bytes()], found, (&blocks, 0));
}

/// ffmpeg reads the milliseconds as a count, whatever their digits, and
/// a time with a sign. mkvmerge reads `,5` as 500 ms, and stops at `+`
/// [measured]. The cue lies at ffmpeg's times
#[test]
fn a_timing_line_of_another_form_puts_its_cue_at_ffmpegs_times() {
    let digits = CUES.replace("00:00:03,000 --> 00:00:04,500", "00:00:03,5 --> 00:00:04,5");
    let found = line(6, IrregularLine::TimingLineAtOtherTimes);
    let blocks = [cue(1), block(3005, 1000, "second\r\nline two"), cue(3)];
    assert_written("in.srt", &[digits.into_bytes()], found, (&blocks, 0));

    let sign = CUES.replace("00:00:03,000 -->", "+00:00:03,000 -->");
    let blocks = [cue(1), cue(2), cue(3)];
    assert_written("in.srt", &[sign.into_bytes()], found, (&blocks, 0));
}

/// ffmpeg reads a cue that starts before 0 there, and the muxer leaves it
/// out. mkvmerge moves it to 0 [measured]
#[test]
fn a_cue_that_starts_before_0_is_left_out() {
    let with = CUES.replace("00:00:03,000 -->", "00:00:-03,000 -->");

    let found = line(6, IrregularLine::CueStartsBefore0);
    let blocks = [cue(1), cue(3)];
    assert_written("in.srt", &each_encoding(&with), found, (&blocks, 1));
}

/// mkvmerge leaves out a cue that ends before it starts. ffmpeg keeps it
/// until the next cue starts. It gives no length to such a cue that no cue
/// starts after, and the muxer leaves that out [measured]
#[test]
fn a_cue_that_ends_before_it_starts_lasts_until_the_next_cue() {
    let with = CUES.replace("00:00:04,500", "00:00:02,500");
    let found = line(6, IrregularLine::CueEndsBeforeItStarts);
    let blocks = [cue(1), block(3000, 2000, "second\r\nline two"), cue(3)];
    assert_written("in.srt", &each_encoding(&with), found, (&blocks, 0));

    let last = CUES.replace("00:00:06,000", "00:00:04,000");
    let found = line(11, IrregularLine::LastCueEndsBeforeItStarts);
    let blocks = [cue(1), cue(2)];
    assert_written("in.srt", &[last.into_bytes()], found, (&blocks, 0));
}

/// mkvmerge takes a timing line without a blank line ahead of its number
/// for text of the cue before. ffmpeg starts a cue at it [measured]
#[test]
fn a_timing_line_out_of_its_place_starts_a_cue() {
    let with = CUES.replace("line two\r\n\r\n3\r\n", "line two\r\n3\r\n");

    let found = line(10, IrregularLine::TimingLineOutOfPlace);
    let blocks = [cue(1), cue(2), cue(3)];
    assert_written("in.srt", &[with.into_bytes()], found, (&blocks, 0));
}

/// mkvmerge does not take a file whose first line is no number for SubRip.
/// ffmpeg leaves out the lines ahead of its first timing line [measured]
#[test]
fn text_ahead_of_the_first_timing_line_is_left_out() {
    let with = CUES.replacen("1\r\n", "1 x\r\n", 1);

    let found = line(1, IrregularLine::TextAheadOfTheFirstCue);
    let blocks = [cue(1), cue(2), cue(3)];
    assert_written("in.srt", &[with.into_bytes()], found, (&blocks, 0));
}

/// That nothing of a SubRip file would be written, for `why`
fn nothing_written(why: WhyNothingIsWritten) -> IrregularLine {
    IrregularLine::NothingWritten {
        of: SubtitleText::SubRip,
        why,
    }
}

/// A cue of `number` and `timing`, whose text is `text`, with the blank
/// line after it
fn cue_of(number: u32, timing: &str, text: &str) -> String {
    format!("{number}\r\n{timing}\r\n{text}\r\n\r\n")
}

/// The cue that the tests add to a file of which nothing would be written
const GOOD: &str = "9\r\n00:00:09,000 --> 00:00:10,000\r\ngood\r\n";

/// The muxer leaves out each cue that starts before 0, that lasts no time,
/// or that holds no text but spaces and tabs [measured]. A file of which it
/// would write no cue would give an empty track, which verify fails. The
/// job is refused before it starts, by the file's first cue
#[test]
fn a_subrip_file_of_which_no_cue_would_be_written_is_refused() {
    let before_0 = [
        cue_of(1, "00:00:-05,000 --> 00:00:01,000", "a"),
        cue_of(2, "00:00:-03,000 --> 00:00:02,000", "b"),
    ]
    .concat();
    let no_time = cue_of(1, "00:00:05,000 --> 00:00:04,000", "a");
    let no_text = [
        cue_of(1, "00:00:01,000 --> 00:00:02,000", "   "),
        cue_of(2, "00:00:03,000 --> 00:00:04,000", "\t"),
    ]
    .concat();
    let mixed = [
        cue_of(1, "00:00:-01,000 --> 00:00:02,000", "a"),
        cue_of(2, "00:00:05,000 --> 00:00:04,000", "b"),
    ]
    .concat();
    for (file, why) in [
        (before_0, WhyNothingIsWritten::EachStartsBefore0),
        (no_time, WhyNothingIsWritten::EachLastsNoTime),
        (no_text, WhyNothingIsWritten::EachHoldsNoText),
        (mixed, WhyNothingIsWritten::EachLeftOut),
    ] {
        assert_refused(
            "in.srt",
            &each_encoding(&file),
            line(2, nothing_written(why)),
        );
    }
}

/// With one cue that the muxer writes, a file whose other cues it leaves
/// out is written, with the warning of its first irregular line. A cue
/// that ends before it starts lasts until the next cue
#[test]
fn a_subrip_file_of_which_one_cue_is_written_is_written_with_a_warning() {
    let before_0 = [
        cue_of(1, "00:00:-05,000 --> 00:00:01,000", "a"),
        cue_of(2, "00:00:-03,000 --> 00:00:02,000", "b"),
        GOOD.to_owned(),
    ]
    .concat();
    let found = line(2, IrregularLine::CueStartsBefore0);
    let blocks = [block(9000, 1000, "good")];
    assert_written("in.srt", &[before_0.into_bytes()], found, (&blocks, 2));

    let no_time = [
        cue_of(1, "00:00:05,000 --> 00:00:04,000", "a"),
        GOOD.to_owned(),
    ]
    .concat();
    let found = line(2, IrregularLine::CueEndsBeforeItStarts);
    let blocks = [block(5000, 4000, "a"), block(9000, 1000, "good")];
    assert_written("in.srt", &[no_time.into_bytes()], found, (&blocks, 0));

    let no_text = [
        cue_of(1, "00:00:01,000 --> 00:00:02,000", "   "),
        GOOD.to_owned(),
    ]
    .concat();
    let outcome = outcome_of("in.srt", no_text.as_bytes());
    assert_eq!(outcome.found, None);
    assert_eq!(outcome.written.unwrap().0, [block(9000, 1000, "good")]);
}

/// ffmpeg's Matroska muxer writes a block's time in 16 bits after its
/// cluster's, which it holds at 0 or later. A cue that starts more than
/// 32.768 s before 0 comes out at another time [measured]. The copy that
/// ffmpeg reads leaves the cue out, and the file is written as the file
/// without it
#[test]
fn a_cue_far_before_0_is_left_out() {
    let far = [
        cue_of(1, "00:00:-40,000 --> 00:00:01,000", "far"),
        GOOD.to_owned(),
    ]
    .concat();

    let found = line(2, IrregularLine::CueStartsBefore0);
    let blocks = [block(9000, 1000, "good")];
    assert_written_as_fixed("in.srt", &far, GOOD, found, &blocks);
}

/// ffprobe takes a text for SubRip where its first line is a number and
/// its second a timing line that ffmpeg reads (`srt_probe`,
/// `libavformat/srtdec.c`). An empty file, one without a timing line and one
/// whose timing lines all have `->` fail at their probe, and no job of them
/// starts [measured]. A file whose first timing line ffmpeg reads is read,
/// and a later `->` joins its cue to the cue before it
/// (`a_cue_whose_timing_line_ffmpeg_does_not_read_is_joined_to_the_cue_before`)
#[tokio::test]
async fn a_subrip_file_without_a_cue_that_ffmpeg_reads_fails_at_its_probe() {
    let dir = tempfile::tempdir().unwrap();
    let arrows = [
        cue_of(1, "00:00:01,000 -> 00:00:02,000", "a"),
        cue_of(2, "00:00:03,000 -> 00:00:04,000", "b"),
    ]
    .concat();
    for text in ["", "1\r\nhello\r\n", &arrows] {
        let path = dir.path().join("in.srt");
        std::fs::write(&path, text).unwrap();
        assert!(
            probe::probe_with(&dev_tools(), &path).await.is_err(),
            "{text:?}"
        );
    }
}
