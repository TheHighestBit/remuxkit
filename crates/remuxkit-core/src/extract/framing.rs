use std::io::{self, Seek, Write};
use std::path::{Path, PathBuf};

use muxkit::encoding::Decoder;
use muxkit::{OneTrackMatroska, SourceTrack};

use super::aac::{Adts, AdtsWriter};
use super::avc::{AvcConfig, AvcWriter};
use super::caf::{AlacConfig, CafWriter};
use super::hevc::{HevcWriter, hevc_record};
use super::ivf::{IvfHeader, IvfWriter};
use super::mpeg_video::MpegVideoWriter;
use super::ogg::OggWriter;
use super::pgs::PgsWriter;
use super::raw::RawWriter;
use super::srt::SrtWriter;
use super::ssa::{SsaHeader, SsaWriter};
use super::vobsub::{VobSubIndex, VobSubWriter};
use super::wav::{WavFormat, WavWriter};
use super::webvtt::WebVttWriter;
use super::{DecodedFrame, ExtractError};
use crate::dovi::Record;
use crate::vorbis_headers::VorbisHeaders;

/// How a track's frames go into its file
pub(super) enum Framing {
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
    /// IVF, written to the file it names
    Ivf(IvfHeader, PathBuf),
    /// The CodecPrivate is the OpusHead
    Opus {
        head: Vec<u8>,
    },
    Vorbis(Box<VorbisHeaders>),
    Alac(AlacConfig),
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
    /// A Matroska file of the track alone, under the data of the track's
    /// entry
    Matroska {
        entry: Vec<u8>,
    },
}

impl Framing {
    /// The framing of `track`, extracted to `path`. Fails naming why the
    /// track cannot be extracted
    pub(super) fn of(
        track: &SourceTrack,
        decoder: &Decoder,
        path: &Path,
    ) -> Result<Framing, String> {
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
            "V_VP8" | "V_VP9" | "V_AV1" => Framing::Ivf(IvfHeader::of(track), path.to_owned()),
            "A_OPUS" => match required()? {
                head if head.starts_with(b"OpusHead") => Framing::Opus {
                    head: head.to_vec(),
                },
                _ => return Err("has a CodecPrivate that is no OpusHead".to_owned()),
            },
            "A_VORBIS" => Framing::Vorbis(Box::new(VorbisHeaders::parse(required()?)?)),
            "A_ALAC" => Framing::Alac(AlacConfig::parse(required()?)?),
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
            codec_id => return Err(format!("is {codec_id}, which remuxkit does not extract")),
        };

        Ok(framing)
    }

    /// The files of a track extracted to `path`. The first is written as
    /// the frames come. VobSub writes a sub file in place of `path`'s
    /// extension, then its index file
    pub(super) fn files(&self, path: &Path) -> Vec<PathBuf> {
        match self {
            Framing::VobSub(index) => vec![path.with_extension("sub"), index.path().clone()],
            _ => vec![path.to_owned()],
        }
    }
}

/// A track's file being written
pub(super) enum Writer<W: Write> {
    Raw(RawWriter<W>),
    Adts(AdtsWriter<W>),
    Wav(WavWriter<W>),
    MpegVideo(MpegVideoWriter<W>),
    Ivf(IvfWriter<W>),
    Ogg(OggWriter<W>),
    Caf(CafWriter<W>),
    Avc(AvcWriter<W>),
    Hevc(HevcWriter<W>),
    Srt(SrtWriter<W>),
    Ssa(SsaWriter<W>),
    WebVtt(WebVttWriter<W>),
    Pgs(PgsWriter<W>),
    VobSub(VobSubWriter<W>),
    Matroska(OneTrackMatroska<W>),
}

impl<W: Write + Seek> Writer<W> {
    /// The writer in `framing` of track `number`, which messages name as
    /// `label`. Its first file goes into `out`, and its head is written at
    /// once
    pub(super) fn new(framing: Framing, number: u64, label: &str, out: W) -> io::Result<Writer<W>> {
        Ok(match framing {
            Framing::Raw { head } => Writer::Raw(RawWriter::new(out, &head)?),
            Framing::Adts(adts) => Writer::Adts(AdtsWriter::new(out, adts, label)),
            Framing::Wav(format) => Writer::Wav(WavWriter::new(out, format, label)?),
            Framing::MpegVideo { sequence_header } => {
                Writer::MpegVideo(MpegVideoWriter::new(out, sequence_header))
            }
            Framing::Ivf(header, path) => Writer::Ivf(IvfWriter::new(out, header, &path)?),
            Framing::Opus { head } => Writer::Ogg(OggWriter::opus(out, &head, number, label)?),
            Framing::Vorbis(headers) => {
                Writer::Ogg(OggWriter::vorbis(out, headers, number, label)?)
            }
            Framing::Alac(config) => Writer::Caf(CafWriter::new(out, config)?),
            Framing::Avc(config) => Writer::Avc(AvcWriter::new(out, config)?),
            Framing::Hevc(record) => Writer::Hevc(HevcWriter::new(out, record)),
            Framing::Srt => Writer::Srt(SrtWriter::new(out)?),
            Framing::Ssa(header) => Writer::Ssa(SsaWriter::new(out, header)?),
            Framing::WebVtt { header } => Writer::WebVtt(WebVttWriter::new(out, &header)?),
            Framing::Pgs => Writer::Pgs(PgsWriter { out }),
            Framing::VobSub(index) => Writer::VobSub(VobSubWriter::new(out, index)),
            Framing::Matroska { entry } => {
                Writer::Matroska(OneTrackMatroska::new(out, &entry, crate::APP)?)
            }
        })
    }

    /// Whether the writer writes a file of subtitle cues
    fn holds_cues(&self) -> bool {
        matches!(
            self,
            Writer::Srt(_)
                | Writer::Ssa(_)
                | Writer::WebVtt(_)
                | Writer::Pgs(_)
                | Writer::VobSub(_)
        )
    }

    /// Writes `frame`. A subtitle file holds no time before 0. It keeps the
    /// part of each cue from 0 on (`DecodedFrame::kept_from_0`)
    pub(super) fn frame(&mut self, frame: DecodedFrame) -> Result<(), ExtractError> {
        let frame = match self.holds_cues() {
            true => match frame.kept_from_0() {
                Some(kept) => kept,
                None => return Ok(()),
            },
            false => frame,
        };

        match self {
            Writer::Raw(writer) => writer.frame(frame)?,
            Writer::Adts(writer) => writer.frame(frame)?,
            Writer::Wav(writer) => writer.frame(frame)?,
            Writer::MpegVideo(writer) => writer.frame(frame)?,
            Writer::Ivf(writer) => writer.frame(frame)?,
            Writer::Ogg(writer) => writer.frame(frame)?,
            Writer::Caf(writer) => writer.frame(frame)?,
            Writer::Avc(writer) => writer.frame(frame)?,
            Writer::Hevc(writer) => writer.frame(frame)?,
            Writer::Srt(writer) => writer.frame(frame)?,
            Writer::Ssa(writer) => writer.frame(frame)?,
            Writer::WebVtt(writer) => writer.frame(frame)?,
            Writer::Pgs(writer) => writer.frame(frame)?,
            Writer::VobSub(writer) => writer.frame(frame)?,
            Writer::Matroska(writer) => {
                let time = u64::try_from(frame.timestamp).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "a frame lies before 0")
                })?;
                writer.frame(time, frame.data, frame.keyframe)?;
            }
        }

        Ok(())
    }

    /// Ends the file of the track messages name as `label`. Returns its
    /// warnings
    pub(super) fn finish(self, label: &str) -> Result<Vec<String>, ExtractError> {
        let mut warnings = Vec::new();
        let mut out = match self {
            Writer::Raw(writer) => writer.out,
            Writer::Adts(writer) => writer.out,
            Writer::Wav(writer) => writer.finish()?,
            Writer::MpegVideo(writer) => writer.out,
            Writer::Ivf(writer) => {
                let (out, warning) = writer.finish()?;
                warnings.extend(warning);
                out
            }
            Writer::Ogg(writer) => writer.finish()?,
            Writer::Caf(writer) => writer.finish()?,
            Writer::Avc(writer) => {
                if writer.cut_frames > 0 {
                    warnings.push(format!(
                        "track {label}: {} frames end in a NAL unit that runs past them, left out",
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
                        "track {label}: {} lines whose ReadOrder is no number, left out",
                        writer.unordered
                    ));
                }

                writer.finish()?
            }
            Writer::WebVtt(writer) => writer.out,
            Writer::Pgs(writer) => writer.out,
            Writer::VobSub(writer) => writer.finish()?,
            Writer::Matroska(writer) => writer.finish()?,
        };
        out.flush()?;

        Ok(warnings)
    }
}
