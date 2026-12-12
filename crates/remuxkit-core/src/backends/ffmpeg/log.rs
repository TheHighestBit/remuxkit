use std::collections::{HashMap, VecDeque};

use super::hardware::HARDWARE_AV1_DECODER;
use crate::spec::TrackRef;

/// The error lines a failure keeps, the last ones: a damaged source can
/// print one per frame before the line that ends the run
pub(crate) const KEPT_ERRORS: usize = 20;

/// The names ffmpeg tags a log line's level with
const LEVELS: [&str; 8] = [
    "panic", "fatal", "error", "warning", "info", "verbose", "debug", "trace",
];

/// The log line of an output stream whose audio parameters changed
/// mid-track, up to the parameters
const PARAMETERS_CHANGED: &str = "Reconfiguring filter graph because audio parameters changed to ";

/// How an error line that x265 or SVT-AV1 prints itself starts, and the
/// encoder's name. Such a line has no level tag of ffmpeg's, like
/// `[error]`. The kept error starts with the name in brackets
const ENCODER_ERRORS: [(&str, &str); 2] = [("x265 [error]: ", "x265"), ("Svt[error]: ", "SVT-AV1")];

/// How the warning starts that follows the error line of a slice ffmpeg
/// skips. A stream that starts on an open GOP has leading pictures no
/// decoder can show. ffmpeg prints an error line and this line for each
/// of their slices, and leaves the pictures out
const SKIPPED_NAL: &str = "Skipping invalid undecodable NALU";

/// How the error line starts that ffmpeg prints when a hardware decoder
/// cannot take the stream. ffmpeg then decodes it in software. ffmpeg's own
/// AV1 decoder decodes only through a hardware API, so a setup that failed
/// leaves it nothing to decode with
pub(super) const FAILED_HARDWARE_SETUP: &str = "Failed setup for format ";

/// How the error line starts that ffmpeg's own AV1 decoder prints when no
/// hardware API decodes the stream. The decoder then gives no frame
pub(super) const NO_HARDWARE_AV1_DECODE: &str =
    "Your platform doesn't support hardware accelerated AV1 decoding";

/// Each GPU encoder and a warning it prints that says nothing of why it
/// fails later
const BENIGN_GPU_ENCODER_WARNINGS: [(&str, &str); 1] = [
    // for a picture at least 3840 pixels wide that it takes from system
    // memory, whose tile columns the driver raises: to three at 3840. The
    // warning names no parameter, so it is passed over whatever the driver
    // changed
    (
        "av1_qsv",
        "Warning in encoder initialization: incompatible video parameters (5)",
    ),
];

/// One line of ffmpeg's log at `level+info`, such as
/// `[ac3 @ 000002a19ed4b400] [error] exponent -2 is out-of-range`
pub(super) struct LogLine<'a> {
    /// The contexts the line names, without their addresses: `ac3`,
    /// `vost#0:0/libx265`
    pub(super) contexts: Vec<&'a str>,
    /// The first context's tag with its address. Two threads of one
    /// decoder share a name and differ by address
    pub(super) first_tag: Option<&'a str>,
    pub(super) level: &'a str,
    pub(super) message: &'a str,
}

impl<'a> LogLine<'a> {
    /// The parts of `line`. `None` for a line without a level, such as one
    /// that x265 prints itself
    pub(super) fn parse(line: &'a str) -> Option<LogLine<'a>> {
        // contexts like `[ac3 @ 000002a19ed4b400]`, then the level
        let mut contexts = Vec::new();
        let mut first_tag = None;
        let mut rest = line.trim();
        let level = loop {
            let (tag, after) = rest.strip_prefix('[')?.split_once(']')?;
            rest = after.trim_start();
            if LEVELS.contains(&tag) {
                break tag;
            }
            first_tag.get_or_insert(tag);
            contexts.push(tag.split_once(" @ ").map_or(tag, |(name, _)| name));
        };

        Some(LogLine {
            contexts,
            first_tag,
            level,
            message: rest,
        })
    }
}

/// What a run says once ffmpeg left its hardware decoder for its software
/// one
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DecoderFallback {
    /// How the job names the decoder then: `CPU (Vulkan failed)`
    pub(crate) name: String,
    /// A warning for each video track the run decodes
    pub(crate) warnings: Vec<String>,
}

/// What ffmpeg's log says of a run
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Log {
    /// The last error lines, without their level and the addresses of
    /// their contexts. The GPU encoder's last warning before one of its
    /// error lines is kept ahead of it
    pub(crate) errors: VecDeque<String>,
    /// How many error lines there were
    pub(crate) error_count: usize,
    /// The ffmpeg encoder of the run's GPU encodes, such as `hevc_nvenc`.
    /// `None` for a run without one
    gpu_encoder: Option<&'static str>,
    /// The GPU encoder's latest warning line, until one of its error lines
    /// follows. NVENC says there why it refuses a stream. A warning in
    /// `BENIGN_GPU_ENCODER_WARNINGS` is passed over
    last_gpu_encoder_warning: Option<String>,
    /// How many of the error lines were the GPU encoder's
    gpu_encoder_error_count: usize,
    /// The GPU encoder's last error line, without its contexts
    last_gpu_encoder_error: Option<String>,
    /// The error lines that x265 and SVT-AV1 printed themselves, by the
    /// encoder's name
    library_errors: Vec<LibraryErrors>,
    /// The latest kept error line of each context, by the context's tag
    /// with its address
    latest_error_of: HashMap<String, String>,
    /// Each output stream whose audio parameters changed mid-track, and
    /// what they first changed to: `0:1` and `48000 Hz, 5.1(side)`
    pub(crate) changes: Vec<(String, String)>,
    /// The source track of each output stream. Sorted by output and
    /// then by stream.
    tracks: Vec<Vec<TrackRef>>,
    /// Whether a hardware decoder failed to start. ffmpeg then decoded in
    /// software
    pub(crate) software_fallback: bool,
    /// What the run says once its hardware decoder failed to start. `None`
    /// for a run without one
    decoder_fallback: Option<DecoderFallback>,
    /// Whether the run copies its streams and decodes nothing
    copies: bool,
    /// The first error line of ffmpeg's own AV1 decoder that says no
    /// hardware API decodes the stream, as the kept error lines hold it
    stopped_hardware_decode: Option<String>,
}

/// The error lines one of x265 and SVT-AV1 printed itself
#[derive(Debug, PartialEq)]
struct LibraryErrors {
    /// The encoder's name: `x265`
    encoder: &'static str,
    count: usize,
    /// The last of them, without its start
    last: String,
}

impl Log {
    /// The empty log of a run whose output streams are made from `tracks`.
    /// `gpu_encoder` is the ffmpeg encoder of the run's GPU encodes
    pub(crate) fn of(tracks: Vec<Vec<TrackRef>>, gpu_encoder: Option<&'static str>) -> Log {
        Log {
            tracks,
            gpu_encoder,
            ..Log::default()
        }
    }

    /// The empty log of a run that copies each of `tracks` into an output
    /// of its own
    pub(crate) fn of_copy(tracks: &[TrackRef]) -> Log {
        Log {
            tracks: tracks.iter().map(|track| vec![*track]).collect(),
            copies: true,
            ..Log::default()
        }
    }

    /// `self`, for a run that says `decoder_fallback` once its hardware
    /// decoder failed to start
    pub(crate) fn with_decoder_fallback(self, decoder_fallback: Option<DecoderFallback>) -> Log {
        Log {
            decoder_fallback,
            ..self
        }
    }

    /// How the job names the decoder once the run's hardware decoder failed
    /// to start. `None` before, and for a run without a hardware decoder
    pub(crate) fn fallback_decoder_name(&self) -> Option<&str> {
        let fallback = self.decoder_fallback.as_ref()?;

        self.software_fallback.then_some(fallback.name.as_str())
    }

    /// The warnings of a run whose hardware decoder failed to start
    pub(crate) fn decoder_fallback_warnings(&self) -> &[String] {
        match &self.decoder_fallback {
            Some(fallback) if self.software_fallback => &fallback.warnings,
            _ => &[],
        }
    }

    /// Whether a hardware decode of AV1 stopped. ffmpeg's own AV1 decoder
    /// has no software to go on in, so frames are missing. The run failed,
    /// also when ffmpeg exited with 0
    pub(crate) fn stopped_hardware_decode(&self) -> bool {
        self.stopped_hardware_decode.is_some()
    }

    /// The error lines a failed run reports: the last ones. Where a
    /// hardware decode of AV1 stopped, the line that says so comes first.
    /// That line is not repeated among the others
    pub(crate) fn failure_errors(&self) -> Vec<String> {
        let Some(stop) = &self.stopped_hardware_decode else {
            return self.errors.iter().cloned().collect();
        };
        let others = (self.errors.iter()).filter(|error| *error != stop);

        std::iter::once(stop).chain(others).cloned().collect()
    }

    /// Takes one line of the log at `level+info`
    pub(crate) fn read(&mut self, line: &str) {
        let line = line.trim();
        let encoder_error = ENCODER_ERRORS
            .iter()
            .find_map(|(start, encoder)| Some((encoder, line.strip_prefix(start)?)));
        if let Some((encoder, message)) = encoder_error {
            self.keep_error(format!("[{encoder}] {message}"));
            match (self.library_errors.iter_mut()).find(|errors| errors.encoder == *encoder) {
                Some(errors) => {
                    errors.count += 1;
                    errors.last = message.to_owned();
                }
                None => self.library_errors.push(LibraryErrors {
                    encoder,
                    count: 1,
                    last: message.to_owned(),
                }),
            }
            return;
        }

        let Some(LogLine {
            contexts,
            first_tag: first_context,
            level,
            message: rest,
        }) = LogLine::parse(line)
        else {
            return;
        };

        match level {
            // the error lines before it came from the decoder failing to start
            "error"
                if rest.starts_with(FAILED_HARDWARE_SETUP)
                    && !contexts.contains(&HARDWARE_AV1_DECODER) =>
            {
                self.software_fallback = true;
                self.errors.clear();
                self.error_count = 0;
                self.latest_error_of.clear();
                self.gpu_encoder_error_count = 0;
                self.last_gpu_encoder_error = None;
                self.library_errors.clear();
            }
            "error" | "fatal" | "panic" => {
                if self.names_gpu_encoder(&contexts) {
                    // the warning before the error says why
                    if let Some(warning) = self.last_gpu_encoder_warning.take() {
                        self.keep_line(warning);
                    }

                    self.gpu_encoder_error_count += 1;
                    self.last_gpu_encoder_error = Some(rest.to_owned());
                }

                let error = format!("{}{rest}", bracketed(&contexts));
                if let Some(context) = first_context {
                    self.latest_error_of
                        .insert(context.to_owned(), error.clone());
                }
                if rest.starts_with(NO_HARDWARE_AV1_DECODE) {
                    (self.stopped_hardware_decode).get_or_insert_with(|| error.clone());
                }
                self.keep_error(error);
            }
            "warning" if self.is_gpu_encoders_own(&contexts) && !self.is_benign(rest) => {
                self.last_gpu_encoder_warning = Some(format!("{}{rest}", bracketed(&contexts)));
            }
            // the error line before it was of a skipped slice, and nothing
            // was concealed
            "warning" if rest.starts_with(SKIPPED_NAL) => {
                let skipped =
                    first_context.and_then(|context| self.latest_error_of.remove(context));
                if let Some(error) = skipped {
                    self.take_back_error(&error);
                }
            }
            "info" => {
                let Some(parameters) = rest.strip_prefix(PARAMETERS_CHANGED) else {
                    return;
                };
                // the filter of an output stream is named `af#0:1`
                let stream = contexts.iter().find_map(|name| name.strip_prefix("af#"));
                let stream = stream.unwrap_or_default();
                if self.changes.iter().all(|(changed, _)| changed != stream) {
                    // the sample rate and the layout, ahead of the sample
                    // format
                    let to: Vec<&str> = parameters.split(", ").take(2).collect();
                    self.changes.push((stream.to_owned(), to.join(", ")));
                }
            }
            _ => {}
        }
    }

    /// Whether a line of `contexts` is the GPU encoder's: `[hevc_nvenc]`,
    /// or its output stream's `[vost#0:0/hevc_nvenc] [enc:hevc_nvenc]`
    fn names_gpu_encoder(&self, contexts: &[&str]) -> bool {
        let Some(encoder) = self.gpu_encoder else {
            return false;
        };

        contexts.iter().any(|name| {
            let stream_encoder = name
                .rsplit_once('/')
                .map(|(_, stream_encoder)| stream_encoder);
            *name == encoder
                || name.strip_prefix("enc:") == Some(encoder)
                || stream_encoder == Some(encoder)
        })
    }

    /// Whether the first of `contexts` is the GPU encoder, as in
    /// `[hevc_nvenc]`. A line of its output stream does not count
    fn is_gpu_encoders_own(&self, contexts: &[&str]) -> bool {
        (self.gpu_encoder).is_some_and(|encoder| contexts.first() == Some(&encoder))
    }

    /// Whether `warning`, a line of the GPU encoder's own, is one of
    /// `BENIGN_GPU_ENCODER_WARNINGS`
    fn is_benign(&self, warning: &str) -> bool {
        (BENIGN_GPU_ENCODER_WARNINGS.iter())
            .any(|&(encoder, benign)| self.gpu_encoder == Some(encoder) && warning == benign)
    }

    /// Counts the error line `error` and keeps it among the last ones
    fn keep_error(&mut self, error: String) {
        self.error_count += 1;
        self.keep_line(error);
    }

    /// Keeps `line` among the last error lines, without counting it
    fn keep_line(&mut self, line: String) {
        if self.errors.len() == KEPT_ERRORS {
            self.errors.pop_front();
        }
        self.errors.push_back(line);
    }

    /// Takes the error line `error` back out of the count and the kept
    /// lines
    fn take_back_error(&mut self, error: &str) {
        self.error_count = self.error_count.saturating_sub(1);
        if let Some(at) = self.errors.iter().rposition(|kept| kept == error) {
            self.errors.remove(at);
        }
    }

    /// Warnings emitted by a successful run
    pub(crate) fn warnings(&self) -> Vec<String> {
        let mut warnings: Vec<String> = self.trackless_warnings().collect();
        warnings.extend(self.change_warnings());
        warnings.extend_from_slice(self.decoder_fallback_warnings());

        warnings
    }

    /// The warnings of a successful run that name no track
    pub(crate) fn trackless_warnings(&self) -> impl Iterator<Item = String> + '_ {
        let of_libraries = (self.library_errors.iter())
            .map(|errors| encoder_errors_warning(errors.encoder, errors.count, &errors.last));

        (self.concealed_warning().into_iter())
            .chain(self.gpu_encoder_errors_warning())
            .chain(of_libraries)
    }

    /// The warning of a successful run that printed error lines other than
    /// an encoder's. Each such line is a decode error that ffmpeg
    /// concealed. `None` when there was none
    pub(crate) fn concealed_warning(&self) -> Option<String> {
        let of_libraries: usize = self.library_errors.iter().map(|errors| errors.count).sum();
        let count = (self.error_count - self.gpu_encoder_error_count - of_libraries) as u64;
        match self.copies {
            true => copy_errors_warning(count),
            false => concealed_errors_warning(count),
        }
    }

    /// The warning of a successful run whose GPU encoder printed error
    /// lines. `None` when it printed none
    fn gpu_encoder_errors_warning(&self) -> Option<String> {
        let encoder = self.gpu_encoder?;
        let last = self.last_gpu_encoder_error.as_deref()?;

        Some(encoder_errors_warning(
            encoder,
            self.gpu_encoder_error_count,
            last,
        ))
    }

    /// A warning for each track whose audio parameters changed mid-track
    pub(crate) fn change_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for (stream, to) in &self.changes {
            let subject = match self.track(stream) {
                Some(track) => format!("audio #{track}"),
                None => format!("stream {stream}"),
            };
            let warning = format!(
                "{subject} changes to {to} mid-track, and is converted to what it started as"
            );
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }

        warnings
    }

    /// The source track of the output stream the log names `stream`: `1:0`
    /// is the first stream of the second output
    fn track(&self, stream: &str) -> Option<TrackRef> {
        let (output, stream) = stream.split_once(':')?;
        let streams = self.tracks.get(output.parse::<usize>().ok()?)?;

        streams.get(stream.parse::<usize>().ok()?).copied()
    }
}

/// Each of `contexts` in brackets with a space after it, such as `[ac3] `.
/// A kept line starts with them
fn bracketed(contexts: &[&str]) -> String {
    contexts.iter().map(|name| format!("[{name}] ")).collect()
}

/// `line`, a line of ffmpeg's log, as a job's error: its contexts without
/// their addresses, then its message. A line without a level comes back
/// trimmed
pub(crate) fn error_message(line: &str) -> String {
    match LogLine::parse(line) {
        Some(LogLine {
            contexts, message, ..
        }) => format!("{}{message}", bracketed(&contexts)),
        None => line.trim().to_owned(),
    }
}

/// Whether `line`, a line of ffmpeg's log, names no context but `NULL`.
/// ffmpeg names a codec context without a codec so. Any such context's
/// line is told apart, the AV1 parser's among them
pub(crate) fn names_only_null_context(line: &str) -> bool {
    LogLine::parse(line).is_some_and(|parsed| parsed.contexts == ["NULL"])
}

/// The warning of a successful run whose encoder `encoder` printed `count`
/// error lines, `last` the last of them
fn encoder_errors_warning(encoder: &str, count: usize, last: &str) -> String {
    match count {
        1 => format!("{encoder} printed an error and went on: {last}"),
        count => format!("{encoder} printed {count} errors and went on, the last: {last}"),
    }
}

/// The warning of `count` error lines a copy printed. `None` when it
/// printed none
fn copy_errors_warning(count: u64) -> Option<String> {
    match count {
        0 => None,
        1 => Some("ffmpeg printed an error while it copied".to_owned()),
        count => Some(format!("ffmpeg printed {count} errors while it copied")),
    }
}

/// The warning of `count` decode errors that ffmpeg concealed. `None` when
/// it concealed none
pub(crate) fn concealed_errors_warning(count: u64) -> Option<String> {
    match count {
        0 => None,
        1 => Some("ffmpeg concealed 1 decode error".to_owned()),
        count => Some(format!("ffmpeg concealed {count} decode errors")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_of_the_null_context_alone_is_told_apart() {
        let parser = "[NULL @ 000001c4a1b2c3d0] [error] Invalid repeated frame header OBU.";
        assert!(names_only_null_context(parser));
        let decoder = "[libdav1d @ 000001c4a1b2c3d0] [error] Error parsing OBU data";
        assert!(!names_only_null_context(decoder));
        let nested = "[NULL @ 000001c4a1b2c3d0] [av1 @ 000001c4a1b2c3e0] [error] Failed";
        assert!(!names_only_null_context(nested));
        assert!(!names_only_null_context("Failed to parse temporal unit."));
    }

    /// ffmpeg 8.1's log of an AC-3 track that turns from stereo to 5.1,
    /// encoded to FLAC
    const TURNING: &str = "\
[info] Stream mapping:
[info]   Stream #0:0 -> #0:0 (ac3 (native) -> flac (native))
[flac @ 0000021746bd9a40] [warning] encoding as 24 bits-per-sample, more is considered experimental. Add -strict experimental if you want to encode more than 24 bits-per-sample
[info] Output #0, matroska, to 'file:out.mka':
[info]   Stream #0:0: Audio: flac ([172][241][0][0] / 0xF1AC), 44100 Hz, stereo, s32 (24 bit), 128 kb/s (default)
[af#0:0 @ 0000021746bd9e00] [info] Reconfiguring filter graph because audio parameters changed to 44100 Hz, 5.1(side), fltp, downmix medatata changed
[out#0/matroska @ 00000217451f0280] [info] video:0KiB audio:396KiB subtitle:0KiB other streams:0KiB global headers:0KiB muxing overhead: 0.255429%
[info] size=     397KiB time=00:00:06.06 bitrate= 536.8kbits/s speed= 361x elapsed=0:00:00.01
";

    /// Its log of a damaged AC-3 track, which it encodes to the end
    const DAMAGED: &str = "\
[ac3 @ 000002a19ed4b400] [error] exponent -2 is out-of-range
[ac3 @ 000002a19ed4b400] [error] error decoding the audio block
[aist#0:0/ac3 @ 000002a19ed4d100] [dec:ac3 @ 000002a19ed4fd40] [warning] corrupt decoded frame
[ac3 @ 000002a19ed4b400] [error] exponent -2 is out-of-range
[ac3 @ 000002a19ed4b400] [error] error decoding the audio block
[aist#0:0/ac3 @ 000002a19ed4d100] [dec:ac3 @ 000002a19ed4fd40] [warning] corrupt decoded frame
[out#0/matroska @ 000002a19ed00240] [info] video:0KiB audio:371KiB subtitle:0KiB other streams:0KiB global headers:0KiB muxing overhead: 0.210471%
";

    /// Its log of a layout libopus refuses
    const REFUSED: &str = "\
[info]   Stream #0:0 -> #0:0 (ac3 (native) -> opus (libopus))
[libopus @ 00000227bfbe9b80] [error] Invalid channel layout 5.1(side) for specified mapping family -1.
[aost#0:0/libopus @ 00000227be1f6380] [enc:libopus @ 00000227be26d5c0] [error] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.
[out#0/matroska @ 00000227be1af880] [error] Nothing was written into output file, because at least one of its streams received no packets.
[info] size=       0KiB time=N/A bitrate=N/A speed=N/A elapsed=0:00:00.00
[info] Conversion failed!
";

    /// Its log of a CRF x265 refuses. x265 prints the first two lines
    /// itself
    const REFUSED_BY_X265: &str = "\
x265 [info]: HEVC encoder version 4.2+37
x265 [error]: Valid quality based range: -qpBDOffsetY to 51
[libx265 @ 000001ed8357adc0] [error] Cannot open libx265 encoder.
[vost#0:0/libx265 @ 000001ed83579b40] [enc:libx265 @ 000001ed8356d9c0] [error] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.
";

    /// Its log of a setting SVT-AV1 refuses. SVT-AV1 prints the first two
    /// lines itself
    const REFUSED_BY_SVT_AV1: &str = "\
Svt[warn]: TPL is disabled for aq_mode 0
Svt[error]: Invalid tune flag [0 - 5, 0 for VQ, 1 for PSNR, 2 for SSIM, 3 for IQ, 4 for MS_SSIM, and 5 for VMAF], your input: 9
[libsvtav1 @ 0000016491acac00] [error] Error setting encoder parameters: bad parameter (0x80001005)
";

    /// Its log of a 4:2:2 picture NVENC refuses. NVENC says why in a
    /// warning, and its error only that no device takes the stream
    const REFUSED_BY_NVENC: &str = "\
[hevc_nvenc @ 00000200204c2040] [warning] YUV422P not supported
[hevc_nvenc @ 00000200204c2040] [fatal] No capable devices found
[vost#0:0/hevc_nvenc @ 000002002052ed80] [enc:hevc_nvenc @ 000002002244b7c0] [error] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.
[vf#0:0 @ 00000200204c23c0] [error] Error sending frames to consumers: Generic error in an external library
";

    /// Its log of an AV1 encode NVENC refuses on a GPU without AV1
    const AV1_REFUSED_BY_NVENC: &str = "\
[av1_nvenc @ 0000012bbe1aef40] [verbose] 1 CUDA capable devices found
[av1_nvenc @ 0000012bbe1aef40] [warning] Codec not supported
[av1_nvenc @ 0000012bbe1aef40] [fatal] No capable devices found
";

    /// Its log of a 4K picture `av1_qsv` takes from system memory and
    /// writes to Matroska on a pipe, which it cannot do
    const AV1_TILED_BY_QSV: &str = "\
[av1_qsv @ 00000213DE605B40] [warning] Warning in encoder initialization: incompatible video parameters (5)
[vost#0:0/av1_qsv @ 00000213DDDE6EC0] [error] Error submitting a packet to the muxer: Invalid data found when processing input
[out#0/matroska @ 00000213DE4E4D40] [error] Error muxing a packet
";

    /// The log of `lines`, read one line at a time
    fn read(lines: &str) -> Log {
        read_encoded_by(None, lines)
    }

    /// The log of `lines` of a run whose GPU encodes are by `gpu_encoder`
    fn read_encoded_by(gpu_encoder: Option<&'static str>, lines: &str) -> Log {
        let mut log = Log::of(Vec::new(), gpu_encoder);
        lines.lines().for_each(|line| log.read(line));

        log
    }

    #[test]
    fn the_error_line_of_a_skipped_leading_slice_is_no_concealed_error() {
        let mut log = Log::default();
        // two decoder threads, each skipping a slice of a leading picture
        log.read("[hevc @ 000002c1a34df800] [error] PPS changed between slices.");
        log.read("[hevc @ 000002c1a34dff40] [error] PPS changed between slices.");
        log.read("[hevc @ 000002c1a34df800] [warning] Skipping invalid undecodable NALU: 8");
        log.read("[hevc @ 000002c1a34dff40] [warning] Skipping invalid undecodable NALU: 8");
        assert_eq!(log.warnings(), Vec::<String>::new());
        assert!(log.errors.is_empty());

        // an error that no skip follows stays
        log.read("[hevc @ 000002c1a34df800] [error] Could not find ref with POC 12");
        log.read("[hevc @ 000002c1a34dff40] [warning] Skipping invalid undecodable NALU: 8");
        assert_eq!(log.warnings(), ["ffmpeg concealed 1 decode error"]);
    }

    #[test]
    fn a_hardware_decoder_that_fails_to_start_is_no_concealed_error() {
        let mut log = Log::default();
        log.read(
            "[AVHWFramesContext @ 0000020c5a4f2a00] [error] Could not create the texture (8007000e)",
        );
        log.read(
            "[hevc @ 000001a4f34d1a80] [error] Failed setup for format vulkan: hwaccel initialisation returned error.",
        );

        assert!(log.software_fallback);
        assert_eq!(log.warnings(), Vec::<String>::new());
    }

    /// ffmpeg's log of an AV1 track whose stream the GPU's Vulkan cannot
    /// decode, from a decode of `-c:v av1` with `-hwaccel vulkan`
    const AV1_NOT_ON_THE_GPU: &str = "\
[av1 @ 0000024293EC0C80] [error] Failed setup for format vulkan: hwaccel initialisation returned error.
[av1 @ 0000024293EC0C80] [error] Your platform doesn't support hardware accelerated AV1 decoding.
[av1 @ 0000024293EC0C80] [error] Failed to get pixel format.
[av1 @ 0000024293EC0C80] [error] Get current frame error
[vist#0:0/av1 @ 0000024293EBB9C0] [dec:av1 @ 0000024293EB5B40] [error] Error submitting packet to decoder: Function not implemented
";

    #[test]
    fn an_av1_decode_whose_hardware_fails_to_set_up_stops_without_a_fallback() {
        let mut log = read(AV1_NOT_ON_THE_GPU);
        assert!(!log.software_fallback);
        assert!(log.stopped_hardware_decode());
        assert_eq!(log.error_count, 5);
        let failed_setup =
            "[av1] Failed setup for format vulkan: hwaccel initialisation returned error.";
        assert_eq!(log.errors.front().map(String::as_str), Some(failed_setup));

        // the line where the decode stopped comes first, also once later
        // lines push it out
        let stop = "[av1] Your platform doesn't support hardware accelerated AV1 decoding.";
        let errors = log.failure_errors();
        assert_eq!((errors.len(), errors[0].as_str()), (5, stop));
        assert_eq!(errors[1], failed_setup);
        for _ in 0..KEPT_ERRORS {
            log.read("[av1 @ 0000024293EC0C80] [error] Missing Sequence Header.");
        }
        let errors = log.failure_errors();
        assert_eq!(errors.len(), KEPT_ERRORS + 1);
        assert_eq!(errors[0], stop);

        // a run without the line has no stop
        let no_stop = read(REFUSED);
        assert!(!no_stop.stopped_hardware_decode());
        assert_eq!(no_stop.failure_errors(), Vec::from(no_stop.errors.clone()));
    }

    #[test]
    fn an_encoders_own_error_line_is_kept_under_the_encoders_name() {
        let x265 = read(REFUSED_BY_X265);
        assert_eq!(
            x265.errors,
            [
                "[x265] Valid quality based range: -qpBDOffsetY to 51",
                "[libx265] Cannot open libx265 encoder.",
                "[vost#0:0/libx265] [enc:libx265] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.",
            ]
        );
        assert_eq!(x265.error_count, 3);

        // a warning of the encoder's is passed over
        let svt_av1 = read(REFUSED_BY_SVT_AV1);
        assert_eq!(
            svt_av1.errors,
            [
                "[SVT-AV1] Invalid tune flag [0 - 5, 0 for VQ, 1 for PSNR, 2 for SSIM, 3 for IQ, 4 for MS_SSIM, and 5 for VMAF], your input: 9",
                "[libsvtav1] Error setting encoder parameters: bad parameter (0x80001005)",
            ]
        );
    }

    #[test]
    fn a_gpu_encoders_failure_keeps_the_warning_that_says_why() {
        let nvenc = read_encoded_by(Some("hevc_nvenc"), REFUSED_BY_NVENC);
        assert_eq!(
            nvenc.errors,
            [
                "[hevc_nvenc] YUV422P not supported",
                "[hevc_nvenc] No capable devices found",
                "[vost#0:0/hevc_nvenc] [enc:hevc_nvenc] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.",
                "[vf#0:0] Error sending frames to consumers: Generic error in an external library",
            ]
        );
        // the warning is kept, and is not counted
        assert_eq!(nvenc.error_count, 3);
        let av1 = read_encoded_by(Some("av1_nvenc"), AV1_REFUSED_BY_NVENC);
        assert_eq!(
            av1.errors,
            [
                "[av1_nvenc] Codec not supported",
                "[av1_nvenc] No capable devices found"
            ]
        );

        // a warning that says nothing of the failure is passed over. A warning
        // before it stays the one kept. Another encoder's same warning stays
        let qsv = read_encoded_by(Some("av1_qsv"), AV1_TILED_BY_QSV);
        let muxer_errors = [
            "[vost#0:0/av1_qsv] Error submitting a packet to the muxer: Invalid data found when processing input",
            "[out#0/matroska] Error muxing a packet",
        ];
        assert_eq!(qsv.errors, muxer_errors);
        let partial =
            "[av1_qsv @ 00000213DE605B40] [warning] Encoder will work with partial HW acceleration";
        let warned_before =
            read_encoded_by(Some("av1_qsv"), &format!("{partial}\n{AV1_TILED_BY_QSV}"));
        assert_eq!(
            warned_before.errors.front().map(String::as_str),
            Some("[av1_qsv] Encoder will work with partial HW acceleration")
        );
        let hevc = AV1_TILED_BY_QSV.replace("av1_qsv", "hevc_qsv");
        let hevc_qsv = read_encoded_by(Some("hevc_qsv"), &hevc);
        assert_eq!(hevc_qsv.errors.len(), 3, "{:?}", hevc_qsv.errors);

        // a run without the GPU encoder passes its warnings over
        assert_eq!(read(REFUSED_BY_NVENC).errors.len(), 3);
        // a warning that no error follows is no error
        let first_line = REFUSED_BY_NVENC.lines().next().unwrap();
        let warned = read_encoded_by(Some("hevc_nvenc"), first_line);
        assert!(warned.errors.is_empty());
    }

    #[test]
    fn a_gpu_encoders_error_lines_are_no_concealed_decode_errors() {
        // lines as a GPU encoder that went on might print them
        let mut log = Log::of(Vec::new(), Some("hevc_vulkan"));
        log.read("[hevc @ 000002c1a34df800] [error] Could not find ref with POC 12");
        log.read("[hevc_vulkan @ 0000020c5a4f2a00] [error] Unable to submit command buffer");
        assert_eq!(
            log.warnings(),
            [
                "ffmpeg concealed 1 decode error",
                "hevc_vulkan printed an error and went on: Unable to submit command buffer",
            ]
        );

        log.read("[vost#0:0/hevc_vulkan @ 0000020c5a4f2b00] [error] Frame dropped");
        assert_eq!(
            log.warnings(),
            [
                "ffmpeg concealed 1 decode error",
                "hevc_vulkan printed 2 errors and went on, the last: Frame dropped",
            ]
        );
    }

    /// x265 turns `hdr10-opt` off on a picture that is not PQ, with an
    /// error line, and encodes
    #[test]
    fn an_error_line_x265_prints_itself_is_no_concealed_decode_error() {
        let turned_off =
            "x265 [error]: Recommended Settings for HDR10-opt: colour primaries should be BT.2020,";
        let mut log = Log::of(Vec::new(), None);
        log.read("[hevc @ 000002c1a34df800] [error] Could not find ref with POC 12");
        log.read(turned_off);
        assert_eq!(
            log.warnings(),
            [
                "ffmpeg concealed 1 decode error",
                "x265 printed an error and went on: Recommended Settings for HDR10-opt: colour primaries should be BT.2020,",
            ]
        );

        log.read("x265 [error]: a second line");
        log.read("Svt[error]: a line of the other encoder");
        assert_eq!(
            log.warnings(),
            [
                "ffmpeg concealed 1 decode error",
                "x265 printed 2 errors and went on, the last: a second line",
                "SVT-AV1 printed an error and went on: a line of the other encoder",
            ]
        );
    }

    #[test]
    fn the_log_gives_its_error_lines_and_the_streams_that_changed() {
        let turning = read(TURNING);
        let changed = [("0:0".to_owned(), "44100 Hz, 5.1(side)".to_owned())];
        assert_eq!(turning.changes, changed);
        assert_eq!(turning.error_count, 0);
        assert_eq!(
            turning.warnings(),
            [
                "stream 0:0 changes to 44100 Hz, 5.1(side) mid-track, and is converted to what it started as"
            ]
        );
        // a stream that changes back and forth is named once
        assert_eq!(read(&format!("{TURNING}{TURNING}")).changes, changed);

        // a track kept and extracted changes in both outputs, and is named
        // once
        let mut both = Log::of(
            vec![vec![TrackRef::input(2)], vec![TrackRef::input(2)]],
            None,
        );
        let extracted = TURNING.replace("af#0:0", "af#1:0");
        let lines = TURNING.lines().chain(extracted.lines());
        lines.for_each(|line| both.read(line));
        assert_eq!(both.changes.len(), 2);
        assert_eq!(
            both.warnings(),
            [
                "audio #2 changes to 44100 Hz, 5.1(side) mid-track, and is converted to what it started as"
            ]
        );

        let damaged = read(DAMAGED);
        assert_eq!(damaged.error_count, 4);
        assert_eq!(damaged.errors[0], "[ac3] exponent -2 is out-of-range");
        assert_eq!(damaged.warnings(), ["ffmpeg concealed 4 decode errors"]);
        let once = read(DAMAGED.lines().next().unwrap());
        assert_eq!(once.warnings(), ["ffmpeg concealed 1 decode error"]);

        // a copy decodes nothing, so its error lines are no decode errors
        let mut copy = Log::of_copy(&[TrackRef::input(0)]);
        DAMAGED.lines().for_each(|line| copy.read(line));
        assert_eq!(copy.warnings(), ["ffmpeg printed 4 errors while it copied"]);

        // the contexts stay, without their addresses
        assert_eq!(
            read(REFUSED).errors,
            [
                "[libopus] Invalid channel layout 5.1(side) for specified mapping family -1.",
                "[aost#0:0/libopus] [enc:libopus] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.",
                "[out#0/matroska] Nothing was written into output file, because at least one of its streams received no packets.",
            ]
        );

        // the last twenty are kept and all are counted
        let many: String = (1..=25).map(|n| format!("[fatal] line {n}\n")).collect();
        let many = read(&many);
        let last: Vec<String> = (6..=25).map(|n| format!("line {n}")).collect();
        assert_eq!((many.errors, many.error_count), (last.into(), 25));

        // a line with no level says nothing
        assert_eq!(
            read("out of memory\n[x265 @ 1] encoded 1 frame\n\n"),
            Log::default()
        );
        assert!(Log::default().warnings().is_empty());
    }
}
