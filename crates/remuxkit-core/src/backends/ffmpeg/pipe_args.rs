use std::ffi::OsString;
use std::path::Path;

use super::{PROGRESS, file};

/// A stream of a file that ffmpeg writes on a pipe
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PipedStream {
    /// The input's stream
    pub(crate) stream: u64,
    /// The codec ffmpeg writes it in. `None` for the stream as the file
    /// has it
    pub(crate) codec: Option<&'static str>,
    /// The bitstream filter ffmpeg puts each of its packets through. `None`
    /// for none
    pub(crate) filter: Option<&'static str>,
    /// Whether ffmpeg's stream copy keeps the frames ahead of the stream's
    /// first keyframe (`-copyinkf`). Without it they are left out
    pub(crate) keeps_frames_ahead_of_a_keyframe: bool,
}

/// What ffmpeg reads
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipedInput<'p> {
    /// The file at the path
    File(&'p Path),
    /// A program stream that remuxkit writes to ffmpeg's stdin. ffmpeg is
    /// told its format. ffmpeg's guess at it from the bytes gave the same
    /// stream on each of 58 program streams [measured, ffmpeg n8.1]
    ProgramStreamOnStdin,
}

/// The arguments that write `streams` of `input` as one Matroska stream on
/// ffmpeg's stdout. The stream's tracks are numbered from 1 in the order
/// of `streams`. `input_options` stand ahead of the input.
///
/// `-copyts` keeps each time as the file has it. Without it ffmpeg starts
/// the file at 0, and so moves subtitles that start late.
///
/// Each stream is mapped by its index. `-map 0` would take a stream of
/// data too, and one fails the Matroska muxer.
///
/// A stream's codec, its bitstream filter and `-copyinkf` name it by its
/// place among the mapped streams.
///
/// ffmpeg's Matroska muxer moves every track later once a time lies before
/// 0. `-avoid_negative_ts disabled` keeps it from that.
///
/// `-fflags +bitexact` leaves out the tag that names ffmpeg's muxer
pub(crate) fn matroska_pipe_args(
    input: PipedInput<'_>,
    input_options: &[String],
    streams: &[PipedStream],
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["-copyts".into()];
    args.extend(input_options.iter().map(OsString::from));
    match input {
        PipedInput::File(path) => args.extend(["-i".into(), file(path)]),
        PipedInput::ProgramStreamOnStdin => {
            args.extend(["-f", "mpeg", "-i", "pipe:0"].map(OsString::from));
        }
    }

    for piped in streams {
        args.extend(["-map".into(), format!("0:{}", piped.stream).into()]);
    }

    args.extend(["-c", "copy"].map(OsString::from));
    for (place, piped) in streams.iter().enumerate() {
        if let Some(codec) = piped.codec {
            args.extend([format!("-c:{place}").into(), codec.into()]);
        }
        if let Some(filter) = piped.filter {
            args.extend([format!("-bsf:{place}").into(), filter.into()]);
        }
        if piped.keeps_frames_ahead_of_a_keyframe {
            args.push(format!("-copyinkf:{place}").into());
        }
    }

    let output = [
        "-avoid_negative_ts",
        "disabled",
        "-fflags",
        "+bitexact",
        "-f",
        "matroska",
        "pipe:1",
    ];
    args.extend(output.map(OsString::from));

    args
}

/// `matroska_pipe_args`, with the stream written to the file `output` in
/// place of stdout. ffmpeg then writes its progress on stdout
pub(crate) fn matroska_file_args(
    input: PipedInput<'_>,
    input_options: &[String],
    streams: &[PipedStream],
    output: &Path,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = PROGRESS.map(OsString::from).to_vec();
    args.extend(matroska_pipe_args(input, input_options, streams));
    if let Some(last) = args.last_mut() {
        *last = file(output);
    }

    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(args: &[OsString]) -> Vec<String> {
        let text = args.iter().map(|arg| arg.to_string_lossy().into_owned());

        text.collect()
    }

    /// ffmpeg reads an option for the file that follows it, and names an
    /// output stream by its place among the mapped ones (ffmpeg's manual,
    /// "Stream specifiers")
    #[test]
    fn the_reads_options_stand_ahead_of_the_input_and_a_codec_names_its_mapped_stream() {
        let streams = [
            PipedStream {
                stream: 4,
                codec: None,
                filter: None,
                keeps_frames_ahead_of_a_keyframe: false,
            },
            PipedStream {
                stream: 1,
                codec: Some("srt"),
                filter: None,
                keeps_frames_ahead_of_a_keyframe: false,
            },
        ];
        let options = ["-fflags".to_owned(), "+genpts".to_owned()];
        let input = PipedInput::File(Path::new("a.avi"));
        let args = text(&matroska_pipe_args(input, &options, &streams));

        let input = args.iter().position(|arg| arg == "-i").unwrap();
        assert_eq!(args[..input], ["-copyts", "-fflags", "+genpts"]);
        assert_eq!(args[input + 1], "file:a.avi");
        // the streams in the order asked for, each by its index
        let maps: Vec<&str> = (args.windows(2).filter(|pair| pair[0] == "-map"))
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(maps, ["0:4", "0:1"]);
        // every stream copied, and the second mapped one in its codec
        let copy = args.iter().position(|arg| arg == "-c").unwrap();
        assert_eq!(args[copy..copy + 4], ["-c", "copy", "-c:1", "srt"]);
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
    }

    /// ffmpeg's `-bsf` and `-copyinkf` are output options, and name an output
    /// stream by its place among the mapped ones (ffmpeg's manual, "Stream
    /// specifiers")
    #[test]
    fn a_filter_names_its_mapped_stream_and_stands_with_the_outputs_options() {
        let streams = [
            PipedStream {
                stream: 2,
                codec: None,
                filter: None,
                keeps_frames_ahead_of_a_keyframe: false,
            },
            PipedStream {
                stream: 0,
                codec: None,
                filter: Some("setts=pts=DTS"),
                keeps_frames_ahead_of_a_keyframe: true,
            },
        ];
        let input = PipedInput::File(Path::new("a.avi"));
        let args = text(&matroska_pipe_args(input, &[], &streams));

        let filter = args.iter().position(|arg| arg == "-bsf:1").unwrap();
        assert_eq!(args[filter + 1], "setts=pts=DTS");
        assert!(filter > args.iter().position(|arg| arg == "-i").unwrap());
        assert_eq!(args.iter().filter(|arg| arg.starts_with("-bsf")).count(), 1);
        let kept: Vec<&String> = args
            .iter()
            .filter(|arg| arg.starts_with("-copyinkf"))
            .collect();
        assert_eq!(kept, ["-copyinkf:1"]);
    }
}
