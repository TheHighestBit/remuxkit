mod aac;
mod avc;
mod blocks;
mod encoding;
#[cfg(test)]
mod framings_tests;
mod golomb;
mod hevc;
mod ivf;
mod mpeg_video;
mod pgs;
mod raw;
mod srt;
mod ssa;
#[cfg(test)]
mod subtitle_framings_tests;
#[cfg(test)]
mod test_streams;
mod text;
mod vobsub;
mod wav;
mod webvtt;

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use self::aac::{Adts, AdtsWriter};
use self::avc::{AvcConfig, AvcWriter};
use self::blocks::{ClusterReader, ReadBlock};
use self::hevc::{HevcWriter, hevc_record};
use self::ivf::{IvfHeader, IvfWriter};
use self::mpeg_video::MpegVideoWriter;
use self::pgs::PgsWriter;
use self::raw::RawWriter;
use self::srt::SrtWriter;
use self::ssa::{SsaHeader, SsaWriter};
use self::vobsub::{VobSubIndex, VobSubWriter};
use self::wav::{WavFormat, WavWriter};
use self::webvtt::WebVttWriter;
use super::copy::{DEFAULT_TIMESTAMP_SCALE, timestamp_scale};
use super::ebml::{children, first_child, read_float, read_uint};
use super::layout::{Layout, read_placed};
use super::track_start::MOST_INFO_BYTES;
use super::{Error, id};
use crate::dovi::{Failure, Progress, Record, job_error, job_outcome};
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::spec::same_path;

pub(crate) use self::encoding::{ContentEncoding, Decoder};

/// The read buffer under the clusters
const READ_BUFFER: usize = 1 << 20;

/// The write buffer of each file written
const WRITE_BUFFER: usize = 1 << 20;

/// Why an extraction stopped
#[derive(Debug, thiserror::Error)]
pub(crate) enum ExtractError {
    #[error("the extraction was cancelled")]
    Cancelled,
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The source is not Matroska as the reader reads it
    #[error("{0}")]
    Source(String),
    /// Track `number` cannot be extracted, or holds a frame its file
    /// cannot take
    #[error("track {number} {reason}")]
    Track { number: u64, reason: String },
    #[error("tracks {first} and {second} would both be written to {}", path.display())]
    SamePath {
        first: u64,
        second: u64,
        path: PathBuf,
    },
}

impl From<Error> for ExtractError {
    fn from(error: Error) -> ExtractError {
        match error {
            Error::Io(error) => ExtractError::Io(error),
            Error::Format(reason) => ExtractError::Source(reason),
        }
    }
}

impl From<ExtractError> for Failure {
    fn from(error: ExtractError) -> Failure {
        match error {
            ExtractError::Cancelled => Failure::Cancelled,
            ExtractError::Io(error) => Failure::Io(error),
            other => Failure::Stream(other.to_string()),
        }
    }
}

/// The fields of a TrackEntry the writers read
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SourceTrack {
    pub(crate) number: u64,
    pub(crate) codec_id: String,
    /// As stored, before the ContentEncodings are undone
    pub(crate) codec_private: Option<Vec<u8>>,
    pub(crate) encodings: Vec<ContentEncoding>,
    /// Nanoseconds
    pub(crate) default_duration: Option<u64>,
    /// Hz. Matroska's default is 8000
    pub(crate) sampling_frequency: f64,
    /// Matroska's default is 1
    pub(crate) channels: u64,
    pub(crate) bit_depth: Option<u64>,
    /// Pixels. 0 when the entry has no Video
    pub(crate) pixel_width: u64,
    pub(crate) pixel_height: u64,
    /// The ISO 639-2 code of Language
    pub(crate) language: Option<String>,
    pub(crate) language_bcp47: Option<String>,
}

impl Default for SourceTrack {
    fn default() -> SourceTrack {
        SourceTrack {
            number: 0,
            codec_id: String::new(),
            codec_private: None,
            encodings: Vec::new(),
            default_duration: None,
            sampling_frequency: 8000.0,
            channels: 1,
            bit_depth: None,
            pixel_width: 0,
            pixel_height: 0,
            language: None,
            language_bcp47: None,
        }
    }
}

impl SourceTrack {
    /// The fields of the TrackEntry whose data is `entry`
    pub(crate) fn from_entry(entry: &[u8]) -> Result<SourceTrack, Error> {
        let mut track = SourceTrack::default();
        for field in children(entry)? {
            match field.header.id {
                id::TRACK_NUMBER => track.number = read_uint(field.data)?,
                id::CODEC_ID => track.codec_id = string_value(field.data),
                id::CODEC_PRIVATE => track.codec_private = Some(field.data.to_vec()),
                id::CONTENT_ENCODINGS => {
                    track.encodings = ContentEncoding::read_all(field.data)?;
                }
                id::DEFAULT_DURATION => track.default_duration = Some(read_uint(field.data)?),
                id::LANGUAGE => track.language = Some(string_value(field.data)),
                id::LANGUAGE_BCP47 => track.language_bcp47 = Some(string_value(field.data)),
                id::AUDIO => {
                    for audio in children(field.data)? {
                        match audio.header.id {
                            id::SAMPLING_FREQUENCY => {
                                track.sampling_frequency = read_float(audio.data)?;
                            }
                            id::CHANNELS => track.channels = read_uint(audio.data)?,
                            id::BIT_DEPTH => track.bit_depth = Some(read_uint(audio.data)?),
                            _ => {}
                        }
                    }
                }
                id::VIDEO => {
                    let size = |id| -> Result<u64, Error> {
                        let found = first_child(field.data, id)?;
                        found.map_or(Ok(0), |child| read_uint(child.data))
                    };
                    track.pixel_width = size(id::PIXEL_WIDTH)?;
                    track.pixel_height = size(id::PIXEL_HEIGHT)?;
                }
                _ => {}
            }
        }

        Ok(track)
    }
}

/// A string element's value. A string may end in NULs
fn string_value(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);

    text.trim_end_matches('\0').to_owned()
}

/// A track to extract, and the file it goes to
#[derive(Debug, Clone)]
pub(crate) struct TrackExtraction {
    pub(crate) track: SourceTrack,
    pub(crate) path: PathBuf,
}

// TODO: attachments, written from their FileData

/// One frame of a track, its ContentEncodings undone
#[derive(Debug, Clone, Copy)]
struct DecodedFrame<'a> {
    data: &'a [u8],
    /// Nanoseconds. The frames of a laced block share its duration evenly
    timestamp: i64,
    keyframe: bool,
    /// Nanoseconds. A frame of a laced block has its share. 0 without a
    /// BlockDuration or a DefaultDuration
    duration: u64,
    /// The CodecState of the frame's BlockGroup, decoded. Only the group's
    /// first frame has it
    codec_state: Option<&'a [u8]>,
    /// The first BlockAdditional of the frame's BlockGroup
    additions: Option<&'a [u8]>,
}

enum Framing {
    /// The frames after a head. FLAC's head is its CodecPrivate
    Raw {
        head: Vec<u8>,
    },
    Adts(Adts),
    Wav(WavFormat),
    /// MPEG-1 or MPEG-2 video, with the CodecPrivate's sequence header
    MpegVideo {
        sequence_header: Option<Vec<u8>>,
    },
    Ivf(IvfHeader),
    Avc(AvcConfig),
    Hevc(Record),
    Srt,
    Ssa(SsaHeader),
    /// The CodecPrivate is the file's header
    WebVtt {
        header: Vec<u8>,
    },
    Pgs,
    VobSub(VobSubIndex),
}

impl Framing {
    /// The framing of `track`, extracted to `path`. Fails naming why the
    /// track cannot be extracted
    fn of(track: &SourceTrack, decoder: &Decoder, path: &Path) -> Result<Framing, String> {
        let codec_private = (track.codec_private.as_deref())
            .map(|data| decoder.codec_private(data))
            .transpose()?;
        let required = || {
            (codec_private.as_deref())
                .ok_or_else(|| format!("has no CodecPrivate, which {} needs", track.codec_id))
        };

        let framing = match track.codec_id.as_str() {
            "A_AC3" | "A_EAC3" | "A_DTS" | "A_MPEG/L1" | "A_MPEG/L2" | "A_MPEG/L3" | "A_MLP"
            | "A_TRUEHD" => Framing::Raw { head: Vec::new() },
            "A_FLAC" => Framing::Raw {
                head: required()?.to_vec(),
            },
            "A_PCM/INT/LIT" | "A_PCM/INT/BIG" | "A_PCM/FLOAT/IEEE" => {
                Framing::Wav(WavFormat::of(track)?)
            }
            "V_MPEG1" | "V_MPEG2" => Framing::MpegVideo {
                sequence_header: codec_private.as_deref().map(<[u8]>::to_vec),
            },
            "V_VP8" | "V_VP9" | "V_AV1" => Framing::Ivf(IvfHeader::of(track)),
            "V_MPEG4/ISO/AVC" => Framing::Avc(AvcConfig::parse(required()?)?),
            "V_MPEGH/ISO/HEVC" => Framing::Hevc(hevc_record(required()?)?),
            "S_TEXT/UTF8" | "S_TEXT/ASCII" => Framing::Srt,
            "S_TEXT/SSA" | "S_TEXT/ASS" | "S_SSA" | "S_ASS" => {
                Framing::Ssa(SsaHeader::parse(&track.codec_id, required()?))
            }
            "S_TEXT/WEBVTT" => Framing::WebVtt {
                header: required()?.to_vec(),
            },
            "S_HDMV/PGS" => Framing::Pgs,
            "S_VOBSUB" => Framing::VobSub(VobSubIndex::of(
                track,
                codec_private.as_deref(),
                path.with_extension("idx"),
            )),
            codec_id if codec_id.starts_with("A_AAC") => {
                Framing::Adts(Adts::of(track, codec_private.as_deref())?)
            }
            // TODO: Ogg, CAF and the ffmpeg route
            codec_id => return Err(format!("is {codec_id}, which remuxkit does not extract")),
        };

        Ok(framing)
    }

    /// The files of a track extracted to `path`. The first is written as
    /// the frames come. VobSub writes a sub file in place of `path`'s
    /// extension, then its index file
    fn files(&self, path: &Path) -> Vec<PathBuf> {
        match self {
            Framing::VobSub(index) => vec![path.with_extension("sub"), index.path().clone()],
            _ => vec![path.to_owned()],
        }
    }
}

/// A track's file being written
enum Writer<W> {
    Raw(RawWriter<W>),
    Adts(AdtsWriter<W>),
    Wav(WavWriter<W>),
    MpegVideo(MpegVideoWriter<W>),
    Ivf(IvfWriter<W>),
    Avc(AvcWriter<W>),
    Hevc(HevcWriter<W>),
    Srt(SrtWriter<W>),
    Ssa(SsaWriter<W>),
    WebVtt(WebVttWriter<W>),
    Pgs(PgsWriter<W>),
    VobSub(VobSubWriter<W>),
}

impl<W: Write + Seek> Writer<W> {
    /// The writer of track `track` in `framing`. Its first file goes into
    /// `out`, and its head is written at once
    fn new(framing: Framing, track: u64, out: W) -> io::Result<Writer<W>> {
        Ok(match framing {
            Framing::Raw { head } => Writer::Raw(RawWriter::new(out, &head)?),
            Framing::Adts(adts) => Writer::Adts(AdtsWriter::new(out, adts, track)),
            Framing::Wav(format) => Writer::Wav(WavWriter::new(out, format, track)?),
            Framing::MpegVideo { sequence_header } => {
                Writer::MpegVideo(MpegVideoWriter::new(out, sequence_header))
            }
            Framing::Ivf(header) => Writer::Ivf(IvfWriter::new(out, header)?),
            Framing::Avc(config) => Writer::Avc(AvcWriter::new(out, config)?),
            Framing::Hevc(record) => Writer::Hevc(HevcWriter::new(out, record)),
            Framing::Srt => Writer::Srt(SrtWriter::new(out)?),
            Framing::Ssa(header) => Writer::Ssa(SsaWriter::new(out, header)?),
            Framing::WebVtt { header } => Writer::WebVtt(WebVttWriter::new(out, &header)?),
            Framing::Pgs => Writer::Pgs(PgsWriter { out }),
            Framing::VobSub(index) => Writer::VobSub(VobSubWriter::new(out, index)),
        })
    }

    fn frame(&mut self, frame: DecodedFrame) -> Result<(), ExtractError> {
        match self {
            Writer::Raw(writer) => writer.frame(frame)?,
            Writer::Adts(writer) => writer.frame(frame)?,
            Writer::Wav(writer) => writer.frame(frame)?,
            Writer::MpegVideo(writer) => writer.frame(frame)?,
            Writer::Ivf(writer) => writer.frame(frame)?,
            Writer::Avc(writer) => writer.frame(frame)?,
            Writer::Hevc(writer) => writer.frame(frame)?,
            Writer::Srt(writer) => writer.frame(frame)?,
            Writer::Ssa(writer) => writer.frame(frame)?,
            Writer::WebVtt(writer) => writer.frame(frame)?,
            Writer::Pgs(writer) => writer.frame(frame)?,
            Writer::VobSub(writer) => writer.frame(frame)?,
        }

        Ok(())
    }

    /// Ends the file of track `track`. Returns its warnings
    fn finish(self, track: u64) -> Result<Vec<String>, ExtractError> {
        let mut warnings = Vec::new();
        let mut out = match self {
            Writer::Raw(writer) => writer.out,
            Writer::Adts(writer) => writer.out,
            Writer::Wav(writer) => writer.finish()?,
            Writer::MpegVideo(writer) => writer.out,
            Writer::Ivf(writer) => writer.finish()?,
            Writer::Avc(writer) => {
                if writer.cut_frames > 0 {
                    warnings.push(format!(
                        "track {track}: {} frames end in a NAL unit that runs past them, left out",
                        writer.cut_frames
                    ));
                }

                writer.out
            }
            Writer::Hevc(writer) => writer.finish()?,
            Writer::Srt(writer) => writer.finish()?,
            Writer::Ssa(writer) => {
                if writer.unordered > 0 {
                    warnings.push(format!(
                        "track {track}: {} lines whose ReadOrder is no number, left out",
                        writer.unordered
                    ));
                }

                writer.finish()?
            }
            Writer::WebVtt(writer) => writer.out,
            Writer::Pgs(writer) => writer.out,
            Writer::VobSub(writer) => writer.finish()?,
        };
        out.flush()?;

        Ok(warnings)
    }
}

/// A track checked for its extraction
struct Checked {
    number: u64,
    default_duration: Option<u64>,
    decoder: Decoder,
    framing: Framing,
    /// The files it writes
    files: Vec<PathBuf>,
}

/// One track being written
struct Writing {
    number: u64,
    default_duration: Option<u64>,
    decoder: Decoder,
    writer: Writer<BufWriter<File>>,
}

/// Writes each of `extractions` from the Matroska file `source` in one
/// read of it. Every track is checked before any file is created.
/// `cancel` is read once a cluster. Returns the files' warnings, and those
/// of a source that is damaged or cut short
pub(crate) fn extract(
    source: &Path,
    extractions: &[TrackExtraction],
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, ExtractError> {
    let mut checked: Vec<Checked> = Vec::with_capacity(extractions.len());
    for extraction in extractions {
        let track = &extraction.track;
        let refused = |reason| ExtractError::Track {
            number: track.number,
            reason,
        };
        let decoder = Decoder::new(&track.encodings).map_err(refused)?;
        let framing = Framing::of(track, &decoder, &extraction.path).map_err(refused)?;
        let files = framing.files(&extraction.path);
        for other in &checked {
            let shared =
                (files.iter()).find(|file| other.files.iter().any(|taken| same_path(taken, file)));
            if let Some(path) = shared {
                return Err(ExtractError::SamePath {
                    first: other.number,
                    second: track.number,
                    path: path.clone(),
                });
            }
        }

        checked.push(Checked {
            number: track.number,
            default_duration: track.default_duration,
            decoder,
            framing,
            files,
        });
    }

    let file = File::open(source)?;
    let len = file.metadata()?.len();
    let mut input = BufReader::with_capacity(READ_BUFFER, file);
    let layout = Layout::read(&mut input)?;
    let info = match layout.first(id::INFO) {
        Some(info) => read_placed(&mut input, info, MOST_INFO_BYTES)?,
        None => None,
    };
    let scale = match &info {
        Some(info) => timestamp_scale(info)?,
        None => DEFAULT_TIMESTAMP_SCALE,
    };

    let mut writing = Vec::with_capacity(checked.len());
    for track in checked {
        let out = BufWriter::with_capacity(WRITE_BUFFER, File::create(&track.files[0])?);
        writing.push(Writing {
            number: track.number,
            default_duration: track.default_duration,
            decoder: track.decoder,
            writer: Writer::new(track.framing, track.number, out)?,
        });
    }

    let mut progress = Progress::new(len, progress);
    let mut warnings = Vec::new();
    if let Some(first) = layout.first_cluster {
        let segment = layout.segment.data_at();
        let end = (layout.segment.header.size).map(|size| segment.saturating_add(size));
        let mut clusters = ClusterReader::new(input, len, first, end)?;
        let numbers: Vec<u64> = writing.iter().map(|w| w.number).collect();
        let wanted = |number| numbers.contains(&number);
        while let Some(cluster) = clusters.next_cluster(&wanted)? {
            if cancel.load(Relaxed) {
                return Err(ExtractError::Cancelled);
            }

            let time = |timecode: i16| {
                let ticks = i128::from(cluster.timestamp) + i128::from(timecode);
                clamped(ticks.saturating_mul(scale.into()))
            };
            for block in &cluster.blocks {
                for track in writing.iter_mut().filter(|w| w.number == block.track) {
                    track.write_block(block, time(block.timecode), scale)?;
                }
            }

            progress.at(clusters.position()?);
        }

        warnings.extend(clusters.take_warnings());
    }

    for track in writing {
        warnings.extend(track.writer.finish(track.number)?);
    }
    progress.at(len);

    Ok(warnings)
}

pub(crate) fn run(
    source: &Path,
    extractions: &[TrackExtraction],
    sink: &Sink,
) -> Result<JobOutcome, JobError> {
    match extract(
        source,
        extractions,
        &mut |p| sink.progress(p),
        sink.cancel(),
    ) {
        Ok(warnings) => Ok(job_outcome(warnings, sink)),
        Err(error) => Err(job_error(error.into(), sink)),
    }
}

impl Writing {
    /// Hands the frames of `block`, at `timestamp` in nanoseconds, to the
    /// writer. The frames of a laced block share its duration evenly. The
    /// duration is the BlockDuration, in ticks of `scale` nanoseconds, or
    /// else the DefaultDuration of each frame
    fn write_block(
        &mut self,
        block: &ReadBlock,
        timestamp: i64,
        scale: u64,
    ) -> Result<(), ExtractError> {
        let in_track = |reason| ExtractError::Track {
            number: self.number,
            reason,
        };
        let count = block.frames().len() as i128;
        let group_duration = block.group.as_ref().and_then(|group| group.duration);
        let duration = match group_duration {
            Some(ticks) => i128::from(ticks).saturating_mul(scale.into()),
            None => i128::from(self.default_duration.unwrap_or(0)) * count,
        };
        let codec_state = (block.group.as_ref())
            .and_then(|group| group.codec_state.as_deref())
            .map(|state| self.decoder.codec_private(state))
            .transpose()
            .map_err(in_track)?;
        let additions = block
            .group
            .as_ref()
            .and_then(|group| group.addition.as_deref());

        for (index, data) in block.frames().enumerate() {
            let data = self.decoder.frame(data).map_err(in_track)?;
            let offset = (index as i128).saturating_mul(duration) / count;
            self.writer.frame(DecodedFrame {
                data: &data,
                timestamp: clamped(i128::from(timestamp).saturating_add(offset)),
                keyframe: block.keyframe,
                duration: u64::try_from(duration / count).unwrap_or(u64::MAX),
                codec_state: codec_state.as_deref().filter(|_| index == 0),
                additions,
            })?;
        }

        Ok(())
    }
}

fn clamped(value: i128) -> i64 {
    value.clamp(i64::MIN.into(), i64::MAX.into()) as i64
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }

    a
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{cluster, matroska, simple_block};

    fn track(number: u64, codec_id: &str) -> SourceTrack {
        SourceTrack {
            number,
            codec_id: codec_id.to_owned(),
            ..SourceTrack::default()
        }
    }

    /// `extract` of `tracks` from a file of one block of track 1. Returns
    /// the result and the files written
    fn extracted(
        tracks: Vec<SourceTrack>,
        cancel: bool,
    ) -> (Result<Vec<String>, ExtractError>, Vec<Vec<u8>>) {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        let file = matroska(vec![cluster(0, vec![simple_block(1, 0, &[1])])]);
        std::fs::write(&input, file).unwrap();
        let extractions: Vec<TrackExtraction> = (tracks.into_iter().enumerate())
            .map(|(n, track)| TrackExtraction {
                track,
                path: dir.path().join(format!("{n}.out")),
            })
            .collect();
        let result = extract(&input, &extractions, &mut |_| {}, &AtomicBool::new(cancel));
        let written = (extractions.iter())
            .filter_map(|e| std::fs::read(&e.path).ok())
            .collect();

        (result, written)
    }

    #[test]
    fn the_raw_codecs_take_their_exact_ids() {
        for codec_id in [
            "A_AC3",
            "A_EAC3",
            "A_DTS",
            "A_MPEG/L1",
            "A_MPEG/L2",
            "A_MPEG/L3",
            "A_MLP",
            "A_TRUEHD",
        ] {
            let framing = Framing::of(&track(1, codec_id), &Decoder::default(), Path::new("out"));
            assert!(matches!(framing, Ok(Framing::Raw { .. })), "{codec_id}");
        }

        for codec_id in ["A_AC3/BSID9", "A_DTS/EXPRESS", "A_MPEG/L2.5", "V_THEORA"] {
            let refused = Framing::of(&track(1, codec_id), &Decoder::default(), Path::new("out"));
            assert!(refused.is_err(), "{codec_id}");
        }
    }

    #[test]
    fn a_track_that_cannot_be_extracted_fails_before_any_file_is_made() {
        let encrypted = SourceTrack {
            encodings: vec![ContentEncoding {
                order: 0,
                scope: 1,
                kind: 1,
                algorithm: 0,
                settings: Vec::new(),
            }],
            ..track(2, "A_AC3")
        };
        for refused in [
            track(2, "A_DTS/EXPRESS"),
            encrypted,
            track(2, "A_FLAC"),
            track(2, "A_PCM/INT/LIT"),
        ] {
            let (result, written) = extracted(vec![track(1, "A_AC3"), refused], false);
            assert!(
                matches!(result, Err(ExtractError::Track { number: 2, .. })),
                "{result:?}"
            );
            assert!(written.is_empty());
        }

        let (result, written) = extracted(vec![track(1, "A_AC3"), track(1, "A_AC3")], false);
        assert!(result.is_ok(), "two files of one track");
        assert_eq!(written.len(), 2);
    }

    #[test]
    fn a_cancelled_extraction_stops_at_a_cluster() {
        let (result, _) = extracted(vec![track(1, "A_AC3")], true);
        assert!(matches!(result, Err(ExtractError::Cancelled)));

        let (result, written) = extracted(vec![track(1, "A_AC3")], false);
        assert!(result.unwrap().is_empty());
        assert_eq!(written, [[1]]);
    }
}
