use std::io::Read;
use std::path::Path;
use std::time::Duration;

use muxkit::ebml::{children, read_float, read_uint, write_uint};
use muxkit::{Frames, Packet, TrackEntry, id};

use super::MuxError;
use super::flac_end_tags::FlacEndTags;
use super::pcm::PcmBlocks;
use super::piped_cut_start::{HeldStart, PipedStart};
use super::piped_entry::last_by_the_restated_default;
use super::piped_joined::JoinedStream;
use super::sound_file_headers::{flac_codec_private_of_file, tta_samples_of_file};
use super::sound_frames::{FramedCodec, FramesInPacket, frames_in_packet};
use crate::probe::FirstFrame;

/// The nanoseconds of a second
const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// How far ffmpeg's time of a counted frame may lie from the frame's count.
/// ffmpeg's stream counts in whole milliseconds
const COUNT_HELD_TO: Duration = Duration::from_millis(1);

/// The samples of each channel in an AC-3 frame (ATSC A/52)
const AC3_FRAME_SAMPLES: u64 = 1536;

/// The samples of each channel in a TrueHD or MLP frame at 44.1 kHz or 48
/// kHz. A frame at a multiple of either rate holds as many times more
const TRUEHD_FRAME_SAMPLES: u64 = 40;

/// The rates whose multiples TrueHD and MLP count in
const TRUEHD_BASE_RATES: [u64; 2] = [48_000, 44_100];

/// The samples of each channel in a frame of MPEG audio of Layer II, and of
/// Layer III at the rates of MPEG-1 (ISO/IEC 11172-3)
const MPEG1_FRAME_SAMPLES: u64 = 1152;

/// The samples of each channel in a frame of Layer III at the rates of
/// MPEG-2, which are below 32 kHz (ISO/IEC 13818-3)
const MPEG2_LAYER_3_FRAME_SAMPLES: u64 = 576;

/// The lowest rate of MPEG-1 audio (ISO/IEC 11172-3)
const MPEG1_LOWEST_RATE: u64 = 32_000;

/// A TTA frame lasts 256/245 of a second (`src/common/tta.h`)
const TTA_FRAME_SECONDS: (u64, u64) = (256, 245);

/// The DefaultDuration mkvmerge states for any TTA track: 256/245 s, to the
/// nearest nanosecond (`src/output/p_tta.cpp`)
const TTA_DEFAULT_DURATION: u64 = 1_044_897_959;

/// A FLAC track's CodecPrivate starts with this marker, and the header of
/// its STREAMINFO follows
pub(super) const FLAC_MARKER: &[u8] = b"fLaC";

/// Where the STREAMINFO's least and most samples of a block lie in a FLAC
/// track's CodecPrivate, 16 bits each
const FLAC_BLOCK_SIZES_AT: usize = 8;

/// Where the STREAMINFO's rate lies in a FLAC track's CodecPrivate. It
/// takes the top 20 of these 32 bits
const FLAC_RATE_AT: usize = 18;

/// The TrackType of audio (RFC 9559, 5.1.4.1.3)
const AUDIO: u64 = 2;

/// The channels an Audio master states where it states none (RFC 9559,
/// 5.1.4.1.29.3)
const DEFAULT_CHANNELS: u64 = 1;

/// The sampling frequency an Audio master states where it states none, in
/// Hz (RFC 9559, 5.1.4.1.29.1)
const DEFAULT_SAMPLING_FREQUENCY: f64 = 8000.0;

/// The bytes of the atom header that may stand ahead of an
/// ALACSpecificConfig in an ALAC track's CodecPrivate: a size, `alac`, a
/// version and flags
const ALAC_ATOM_HEADER_BYTES: usize = 12;

/// What the plan knows of a sound stream of a file that ffmpeg's pipe
/// carries
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PipedSound {
    /// The stream's index in the file
    pub(crate) stream: u64,
    /// What the header of its first frame says, where the probe read it
    pub(crate) first_frame: Option<FirstFrame>,
    /// Whether each of its frames lies at its count of frames from 0, as
    /// mkvmerge times a file of sound alone
    pub(crate) counted: bool,
    /// The ticks a second of the clock that ffmpeg times a counted frame
    /// in, where ffmpeg cuts each frame's length down to a whole tick of
    /// it. `None` where ffmpeg times the frames by their samples
    pub(crate) ffmpeg_ticks_a_second: Option<u64>,
    /// How ffmpeg's stream times its first frames
    pub(crate) start: PipedStart,
    /// The bytes ahead of its first frame that ffmpeg's parser drops, as the
    /// probe counted them. The read warns of them with the bytes it leaves
    /// out
    pub(crate) bytes_dropped_ahead: u64,
}

/// How mkvmerge rounds a count of samples to nanoseconds
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rounding {
    Down,
    /// To the nearest, a half up
    Nearest,
}

/// `samples` at `rate` in nanoseconds, rounded as `rounding` says. `rate`
/// is a `Framing`'s, which is not 0
fn nanos(samples: u64, rate: u64, rounding: Rounding) -> u64 {
    let scaled = u128::from(samples) * NANOS_PER_SECOND;
    let rate = u128::from(rate);
    let nanos = match rounding {
        Rounding::Down => scaled / rate,
        Rounding::Nearest => (2 * scaled + rate) / (2 * rate),
    };

    u64::try_from(nanos).unwrap_or(u64::MAX)
}

/// How long each frame of a sound track lasts, and how mkvmerge times the
/// track's frames by it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Framing {
    /// The samples of each channel in a frame
    samples: u64,
    /// The rate the samples are counted at, in Hz
    rate: u64,
    /// How the start of each frame rounds
    starts: Rounding,
    /// mkvmerge's DefaultDuration of the track, in nanoseconds. `None`
    /// where mkvmerge states none
    default_duration: Option<u64>,
    /// What states the samples of each frame, where the frame does.
    /// mkvmerge gives such a frame the duration it states, the last one too
    stated_by: Option<StatedBy>,
    /// The samples of each channel in the whole track, where a TTA file's
    /// header states them. mkvmerge times the last frame by them
    tta_samples: Option<u64>,
}

/// What states the samples of each frame of a track
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatedBy {
    /// A FLAC frame's header
    FlacHeader,
    /// The first 32 bits of a WavPack frame in Matroska, little-endian (the
    /// Matroska codec specifications, `A_WAVPACK4`)
    WavPackSamples,
}

impl StatedBy {
    /// The samples of each channel that `frame` states
    fn samples(self, frame: &[u8]) -> Option<u64> {
        match self {
            StatedBy::FlacHeader => flac_frame_samples(frame),
            StatedBy::WavPackSamples => Some(u32::from_le_bytes(*frame.first_chunk()?).into()),
        }
    }

    /// How mkvmerge rounds a frame's duration (`src/output/p_flac.cpp`,
    /// `src/output/p_wavpack.cpp`)
    fn rounding(self) -> Rounding {
        match self {
            StatedBy::FlacHeader => Rounding::Down,
            StatedBy::WavPackSamples => Rounding::Nearest,
        }
    }
}

impl Framing {
    /// The framing of frames of `samples` at `rate`. `None` where either
    /// is 0. A file's header may state a rate of 0
    fn new(samples: u64, rate: u64) -> Option<Framing> {
        (samples > 0 && rate > 0).then(|| Framing {
            samples,
            rate,
            starts: Rounding::Down,
            default_duration: Some(nanos(samples, rate, Rounding::Down)),
            stated_by: None,
            tta_samples: None,
        })
    }

    /// Where frame `frame` starts, counted from 0
    fn start_of(&self, frame: u64) -> Duration {
        let samples = frame.saturating_mul(self.samples);

        Duration::from_nanos(nanos(samples, self.rate, self.starts))
    }

    /// Where ffmpeg's stream has frame `frame`, counted from 0. `ticks` is
    /// the ticks a second of the clock that ffmpeg times the frames in, by
    /// a length cut down to a whole tick. Where it is `None`, ffmpeg times
    /// them by their samples
    fn start_in_ffmpeg(&self, frame: u64, ticks: Option<u64>) -> Duration {
        let Some(ticks) = ticks.filter(|ticks| *ticks > 0) else {
            return self.start_of(frame);
        };

        let ticks = u128::from(ticks);
        let frame_ticks = u128::from(self.samples) * ticks / u128::from(self.rate);
        let nanos = u128::from(frame) * frame_ticks * NANOS_PER_SECOND / ticks;

        Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }
}

/// The CodecID of `entry`, without the zeros a string may end with
fn codec_id_of(entry: &TrackEntry) -> &[u8] {
    let codec_id = entry.child(id::CODEC_ID).unwrap_or_default();
    let end = codec_id
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |at| at + 1);

    &codec_id[..end]
}

/// The value of the child `child` of the Audio master of `entry`
fn of_audio(entry: &TrackEntry, child: id::Id) -> Option<&[u8]> {
    let audio = entry.child(id::AUDIO)?;
    let field = children(audio)
        .ok()?
        .into_iter()
        .find(|field| field.header.id == child)?;

    Some(field.data)
}

/// The SamplingFrequency of `entry`, where it is a whole number of Hz
pub(super) fn rate_of(entry: &TrackEntry) -> Option<u64> {
    let rate = read_float(of_audio(entry, id::SAMPLING_FREQUENCY)?).ok()?;

    (rate >= 1.0 && rate.fract() == 0.0 && rate < 1e9).then_some(rate as u64)
}

/// The least and the most samples of a block and the rate that the
/// STREAMINFO of a FLAC track's CodecPrivate `private` states
pub(super) fn flac_stream_info(private: &[u8]) -> Option<(u64, u64, u64)> {
    // the block header after the marker: the last flag and 7 bits of type.
    // A STREAMINFO is type 0
    let is_stream_info = private.starts_with(FLAC_MARKER) && *private.get(4)? & 0x7F == 0;
    let sizes = private.get(FLAC_BLOCK_SIZES_AT..FLAC_BLOCK_SIZES_AT + 4)?;
    let least = u16::from_be_bytes([sizes[0], sizes[1]]);
    let most = u16::from_be_bytes([sizes[2], sizes[3]]);
    let rate = u32::from_be_bytes(*private.get(FLAC_RATE_AT..)?.first_chunk()?) >> 12;

    is_stream_info.then_some((least.into(), most.into(), rate.into()))
}

/// The bits a sample that the STREAMINFO of a FLAC track's CodecPrivate
/// `private` states. They take 5 bits after the rate and the channels, as
/// the count less 1: the last bit of the STREAMINFO's byte 12 and the top 4
/// of its byte 13 (the FLAC format, STREAMINFO)
fn flac_stream_bits(private: &[u8]) -> Option<u32> {
    let info = private.get(FLAC_BLOCK_SIZES_AT..)?;
    let less_1 = u32::from(*info.get(12)? & 1) << 4 | u32::from(*info.get(13)? >> 4);

    Some(less_1 + 1)
}

/// The frame length an ALACSpecificConfig in an ALAC track's CodecPrivate
/// `private` states: its first 32 bits (Apple's ALAC specification)
fn alac_frame_length(private: &[u8]) -> Option<u64> {
    let config = match private.get(4..8) {
        Some(b"alac") => private.get(ALAC_ATOM_HEADER_BYTES..)?,
        _ => private,
    };

    Some(u32::from_be_bytes(*config.first_chunk()?).into())
}

/// How long the last frame of a TTA track lasts, as mkvmerge counts it:
/// the track's `samples` less `before` frames of 256/245 s at `rate`, to the
/// nearest nanosecond (`src/input/r_tta.cpp`). The frames before it count
/// at their exact length, not at their whole samples
fn tta_last_frame_nanos(samples: u64, before: u64, rate: u64) -> u64 {
    let (seconds, of) = TTA_FRAME_SECONDS;
    let whole = u128::from(samples) * NANOS_PER_SECOND * u128::from(of);
    let framed = u128::from(before) * u128::from(seconds) * NANOS_PER_SECOND * u128::from(rate);
    let denominator = u128::from(rate) * u128::from(of);
    let nanos = (2 * whole.saturating_sub(framed) + denominator) / (2 * denominator);

    u64::try_from(nanos).unwrap_or(u64::MAX)
}

/// The samples of each channel in the FLAC frame `frame`, as its header
/// states them (the FLAC format, "Frame header"). `None` for a header that
/// does not read
pub(super) fn flac_frame_samples(frame: &[u8]) -> Option<u64> {
    let header = frame.get(..5)?;
    // the sync code, a reserved bit, and the blocking strategy
    if header[0] != 0xFF || header[1] & 0xFE != 0xF8 {
        return None;
    }

    // the frame or sample number is coded as UTF-8 codes a character. Its
    // first byte's leading ones count its bytes
    let number_bytes = match header[4].leading_ones() as usize {
        0 => 1,
        bytes @ 2..=7 => bytes,
        _ => return None,
    };
    let after_number = frame.get(4 + number_bytes..)?;
    let samples = match header[2] >> 4 {
        1 => 192,
        code @ 2..=5 => 576 << (code - 2),
        6 => u64::from(*after_number.first()?) + 1,
        7 => u64::from(u16::from_be_bytes(*after_number.first_chunk()?)) + 1,
        code @ 8..=15 => 256 << (code - 8),
        _ => return None,
    };

    Some(samples)
}

/// How mkvmerge frames a sound track of `entry`, whose first frame's header
/// says `first_frame` where the probe read it. `None` where the frame
/// length cannot be stated with certainty, and for any other codec. PCM is
/// cut into blocks (`PcmBlocks`).
///
/// mkvmerge counts each frame's start from its samples, cut down to a
/// nanosecond. It rounds a WavPack frame's start to the nearest. It states
/// one frame as the DefaultDuration, cut down to a nanosecond. It rounds a
/// DTS frame to the nearest. It states 256/245 s for TTA. It states none
/// for TrueHD, MLP and ALAC (`src/output/p_*.cpp`) [measured]
fn framing_of(entry: &TrackEntry, first_frame: Option<FirstFrame>) -> Option<Framing> {
    let rate = rate_of(entry);
    let from_header = first_frame.map(|frame| (u64::from(frame.samples), u64::from(frame.rate)));
    let framing = match codec_id_of(entry) {
        b"A_AC3" => {
            let (samples, rate) = from_header.or(Some((AC3_FRAME_SAMPLES, rate?)))?;
            Framing::new(samples, rate)?
        }
        b"A_EAC3" => {
            let (samples, rate) = from_header?;
            Framing::new(samples, rate)?
        }
        b"A_DTS" => {
            let (samples, rate) = from_header?;
            let framing = Framing::new(samples, rate)?;
            Framing {
                default_duration: Some(nanos(samples, rate, Rounding::Nearest)),
                ..framing
            }
        }
        b"A_TRUEHD" | b"A_MLP" => {
            let rate = rate?;
            let base = TRUEHD_BASE_RATES
                .into_iter()
                .find(|base| rate % base == 0)?;
            Framing {
                default_duration: None,
                ..Framing::new(TRUEHD_FRAME_SAMPLES * (rate / base), rate)?
            }
        }
        b"A_FLAC" => {
            let (least, most, rate) = flac_stream_info(entry.codec_private()?)?;
            if least != most {
                return None;
            }

            Framing {
                stated_by: Some(StatedBy::FlacHeader),
                ..Framing::new(most, rate)?
            }
        }
        b"A_MPEG/L2" => Framing::new(MPEG1_FRAME_SAMPLES, rate?)?,
        b"A_MPEG/L3" => {
            let rate = rate?;
            let samples = match rate >= MPEG1_LOWEST_RATE {
                true => MPEG1_FRAME_SAMPLES,
                false => MPEG2_LAYER_3_FRAME_SAMPLES,
            };
            Framing::new(samples, rate)?
        }
        b"A_TTA1" => {
            let rate = rate?;
            let (seconds, of) = TTA_FRAME_SECONDS;
            // the samples of a frame are rounded to the nearest
            let samples = (2 * rate * seconds + of) / (2 * of);
            Framing {
                default_duration: Some(TTA_DEFAULT_DURATION),
                ..Framing::new(samples, rate)?
            }
        }
        b"A_ALAC" => Framing {
            default_duration: None,
            ..Framing::new(alac_frame_length(entry.codec_private()?)?, rate?)?
        },
        b"A_WAVPACK4" => {
            let (samples, rate) = from_header?;
            Framing {
                starts: Rounding::Nearest,
                stated_by: Some(StatedBy::WavPackSamples),
                ..Framing::new(samples, rate)?
            }
        }
        _ => return None,
    };

    Some(framing)
}

/// The blocks a PCM track of `entry` is cut into. `None` for a track that
/// holds no PCM, or whose entry does not say how wide its samples are
fn pcm_blocks_of(entry: &TrackEntry) -> Option<PcmBlocks> {
    if !codec_id_of(entry).starts_with(b"A_PCM/") {
        return None;
    }

    let channels = read_uint(of_audio(entry, id::CHANNELS)?).ok()?;
    let bits = read_uint(of_audio(entry, id::BIT_DEPTH)?).ok()?;
    let sample_bytes = usize::try_from(channels.checked_mul(bits.div_ceil(8))?).ok()?;

    PcmBlocks::new(rate_of(entry)?, sample_bytes)
}

/// `entry` with `bits` as the bit depth of its Audio master
fn with_bit_depth(entry: &mut TrackEntry, bits: u8) -> Result<(), muxkit::Error> {
    let audio = entry.child(id::AUDIO).unwrap_or_default();
    let mut master = Vec::with_capacity(audio.len() + 3);
    for child in children(audio)? {
        if child.header.id != id::BIT_DEPTH {
            master.extend_from_slice(child.bytes);
        }
    }
    write_uint(&mut master, id::BIT_DEPTH, bits.into());
    entry.set_child(id::AUDIO, Some(&master));

    Ok(())
}

/// `entry` without the children of its Audio master that state their
/// default, as mkvmerge writes them. ffmpeg states a mono track's Channels
/// and a SamplingFrequency of 8 kHz
fn without_defaults(entry: &mut TrackEntry) -> Result<(), muxkit::Error> {
    let Some(audio) = entry.child(id::AUDIO) else {
        return Ok(());
    };

    let mut master = Vec::with_capacity(audio.len());
    for child in children(audio)? {
        let default = match child.header.id {
            id::CHANNELS => read_uint(child.data).ok() == Some(DEFAULT_CHANNELS),
            id::SAMPLING_FREQUENCY => {
                read_float(child.data).ok() == Some(DEFAULT_SAMPLING_FREQUENCY)
            }
            _ => false,
        };
        if !default {
            master.extend_from_slice(child.bytes);
        }
    }
    entry.set_child(id::AUDIO, Some(&master));

    Ok(())
}

/// How the read of a pipe times the packets of one of its tracks
#[derive(Debug)]
enum Clock {
    /// At the times of ffmpeg's stream
    Piped,
    /// Each frame at its count of frames from 0. `given` frames are given.
    /// ffmpeg wrote `written` packets. A packet left out for holding no
    /// whole frame counts among them. `ffmpeg_ticks` is the
    /// `PipedSound::ffmpeg_ticks_a_second` of the track
    Counted {
        framing: Framing,
        ffmpeg_ticks: Option<u64>,
        given: u64,
        written: u64,
    },
    /// PCM, in blocks counted from the track's first time
    Blocked(PcmBlocks),
}

/// How the read of a pipe times the packets of each of its tracks, and
/// holds them to whole frames, by the track's place in the pipe
#[derive(Debug)]
pub(super) struct SoundClocks {
    clocks: Vec<Clock>,
    /// The codec whose whole frames each track's packets are held to.
    /// `None` for a track of another codec
    framed: Vec<Option<FramedCodec>>,
    /// The bytes left out of each track that hold no whole frame
    left_out_bytes: Vec<u64>,
    /// The tags at the end of each track's FLAC file, which are cut off
    /// its last packet. `None` for a track of another kind
    end_tags: Vec<Option<FlacEndTags>>,
    /// The first frames of each track that ffmpeg's stream does not time
    /// as the file does, held until their times are known. `None` for a
    /// track whose times are ffmpeg's
    starts: Vec<Option<HeldStart>>,
}

impl SoundClocks {
    /// The clocks of the tracks of a pipe, whose entries are `entries`.
    /// Track `n` of the pipe is the stream at index `streams[n]` of the
    /// file. `sound` is what the plan knows of the file's sound streams.
    ///
    /// Each entry of sound takes the DefaultDuration mkvmerge states for
    /// it, where its frame length is known, and a DTS entry the bits of a
    /// sample its core states, as mkvmerge writes them. The entry of a
    /// codec whose frame length is not known keeps ffmpeg's
    pub(super) fn new(
        entries: &mut [TrackEntry],
        streams: &[u64],
        sound: &[PipedSound],
        path: &Path,
    ) -> Result<SoundClocks, muxkit::Error> {
        let mut clocks = Vec::with_capacity(entries.len());
        let mut framed = Vec::with_capacity(entries.len());
        let mut end_tags = Vec::with_capacity(entries.len());
        let mut starts = Vec::with_capacity(entries.len());
        let mut left_out_bytes = Vec::with_capacity(entries.len());
        for (entry, stream) in entries.iter_mut().zip(streams) {
            let planned = sound.iter().find(|sound| sound.stream == *stream);
            let first_frame = planned.and_then(|sound| sound.first_frame);
            framed.push(FramedCodec::of_track(codec_id_of(entry), first_frame));
            let counted = planned.is_some_and(|sound| sound.counted);
            let ffmpeg_ticks = planned.and_then(|sound| sound.ffmpeg_ticks_a_second);
            let track_type = entry
                .child(id::TRACK_TYPE)
                .and_then(|data| read_uint(data).ok());
            // ffmpeg states that the blocks are not laced. mkvmerge leaves
            // the flag at its default, and laces them
            if track_type == Some(AUDIO) {
                entry.set_child(id::FLAG_LACING, None);
            }
            let flac_file = counted && codec_id_of(entry) == b"A_FLAC";
            if let Some(private) = flac_file
                .then(|| flac_codec_private_of_file(path))
                .flatten()
            {
                entry.set_child(id::CODEC_PRIVATE, Some(&private));
            }
            let stream_bits = entry.codec_private().and_then(flac_stream_bits);
            let tags = flac_file.then(|| FlacEndTags::of_file(path, stream_bits.unwrap_or(0)));
            end_tags.push(tags.flatten());
            // ffmpeg times the frames of a FLAC file whose STREAMINFO states a
            // rate of 0 in ticks of 90 kHz. Frames of 104 ms lie 51 ms apart
            // in its stream [measured]
            let stream_info = entry.codec_private().and_then(flac_stream_info);
            if flac_file && stream_info.is_some_and(|(_, _, rate)| rate == 0) {
                let reason = "the source's STREAMINFO states a sample rate of 0, and ffmpeg's times \
                              of its frames do not hold";
                return Err(muxkit::Error::Format(reason.to_owned()));
            }
            let tta_file = counted && codec_id_of(entry) == b"A_TTA1";
            let framing = framing_of(entry, first_frame).map(|framing| Framing {
                tta_samples: tta_file.then(|| tta_samples_of_file(path)).flatten(),
                ..framing
            });
            if let Some(framing) = framing {
                entry.set_default_duration(framing.default_duration.map(Duration::from_nanos));
            }
            let source_bits = first_frame.and_then(|frame| frame.source_bits);
            if let Some(bits) = source_bits.filter(|_| codec_id_of(entry) == b"A_DTS") {
                with_bit_depth(entry, bits)?;
            }

            // a Blu-ray's LPCM comes as PCM, and is cut as a WAV file's is
            let blocks = pcm_blocks_of(entry);
            if let Some(blocks) = &blocks {
                let block = Duration::from_nanos(blocks.block_nanos());
                entry.set_default_duration(Some(block));
            }
            if track_type == Some(AUDIO) {
                without_defaults(entry)?;
            }
            // AAC has no framing here. Its entry states a frame's length
            // (`aac_entry_as_mkvmerge_writes_it`)
            let frame = framing.map(|framing| framing.start_of(1));
            let start = planned.map_or(PipedStart::AsTheFile, |sound| sound.start);
            starts.push(HeldStart::of(start, frame.or(entry.default_duration())));
            left_out_bytes.push(planned.map_or(0, |sound| sound.bytes_dropped_ahead));

            let clock = match (counted, framing, blocks) {
                (_, _, Some(blocks)) => Clock::Blocked(blocks),
                (true, Some(framing), None) => Clock::Counted {
                    framing,
                    ffmpeg_ticks,
                    given: 0,
                    written: 0,
                },
                _ => Clock::Piped,
            };
            clocks.push(clock);
        }

        Ok(SoundClocks {
            left_out_bytes,
            clocks,
            framed,
            end_tags,
            starts,
        })
    }

    /// The time of the next packet of the pipe's track at `place`, which
    /// ffmpeg's stream has at `time`. A counted frame lies at its count of
    /// frames given.
    ///
    /// ffmpeg times a packet that holds no frame as a frame [measured].
    /// `time` is held to where ffmpeg times a packet after as many packets
    /// as it wrote (`Framing::start_in_ffmpeg`). The read fails where it
    /// lies more than a millisecond from there: the file's frames do not
    /// follow its frame length
    pub(super) fn time_of(&self, place: usize, time: Duration) -> Result<Duration, MuxError> {
        let Some(Clock::Counted {
            framing,
            ffmpeg_ticks,
            given,
            written,
        }) = self.clocks.get(place)
        else {
            return Ok(time);
        };

        let at_written = framing.start_in_ffmpeg(*written, *ffmpeg_ticks);
        if time.abs_diff(at_written) > COUNT_HELD_TO {
            return Err(MuxError::Failed(format!(
                "the source's frames do not follow its frame length of {} samples at {} Hz: \
                 packet {written} lies at {time:?} in ffmpeg's stream, where that frame length \
                 puts it at {at_written:?}",
                framing.samples, framing.rate
            )));
        }

        Ok(framing.start_of(*given))
    }

    /// Leaves out the next packet of `stream`, ffmpeg's stream, where it
    /// holds no whole frame of its track's codec (`frames_in_packet`).
    /// Gives whether it left the packet out. The output would have the
    /// packet at `time`, which a track's first frames held may take
    /// (`HeldStart::left_out_at`).
    ///
    /// The packet's frames are looked at where the stream holds them. A
    /// packet that is left out is gone before its time is given
    pub(super) fn left_out_without_a_frame<R: Read>(
        &mut self,
        stream: &mut JoinedStream<R>,
        time: Option<Duration>,
    ) -> Result<bool, muxkit::Error> {
        let number = stream.next_track()?;
        let Some(place) = number.and_then(|number| usize::try_from(number.checked_sub(1)?).ok())
        else {
            return Ok(false);
        };
        let Some(Some(codec)) = self.framed.get(place).copied() else {
            return Ok(false);
        };
        let frames = stream.next_frames()?;
        let Some(frame) = frames.and_then(|frames| frames.only()) else {
            return Ok(false);
        };
        if frames_in_packet(codec, frame) != FramesInPacket::NoFrame {
            return Ok(false);
        }

        let bytes = frame.len() as u64;
        stream.next_packet()?;
        self.left_out_bytes[place] += bytes;
        if let Some(Clock::Counted { written, .. }) = self.clocks.get_mut(place) {
            *written += 1;
        }
        if let (Some(Some(start)), Some(time)) = (self.starts.get_mut(place), time) {
            start.left_out_at(time);
        }

        Ok(true)
    }

    /// Leaves out the next packet of `stream`, ffmpeg's stream, where it is
    /// the last packet of a FLAC file and its frame does not read
    /// (`FlacEndTags::leaves_out_the_last_packet`). Gives whether it left
    /// the packet out. A packet that is left out is gone before its time is
    /// given
    pub(super) fn left_out_as_an_unread_last_frame<R: Read>(
        &mut self,
        stream: &mut JoinedStream<R>,
    ) -> Result<bool, muxkit::Error> {
        let number = stream.next_track()?;
        let Some(place) = number.and_then(|number| usize::try_from(number.checked_sub(1)?).ok())
        else {
            return Ok(false);
        };
        let Some(Some(tags)) = self.end_tags.get_mut(place) else {
            return Ok(false);
        };
        let frames = stream.next_frames()?;
        let Some(frame) = frames.and_then(|frames| frames.only()) else {
            return Ok(false);
        };
        if !tags.leaves_out_the_last_packet(frame) {
            return Ok(false);
        }

        stream.next_packet()?;
        if let Some(Clock::Counted { written, .. }) = self.clocks.get_mut(place) {
            *written += 1;
        }

        Ok(true)
    }

    /// Cuts `packet`, the next packet of the pipe's track at `place`, to the
    /// whole frames in it, where the track's codec is one whose frames are
    /// read. The bytes that are no frame are counted as left out. Each
    /// packet without a whole frame is left out ahead of this
    /// (`left_out_without_a_frame`)
    fn cut_to_whole_frames(&mut self, place: usize, packet: &mut Packet<'_>) {
        let Some(Some(codec)) = self.framed.get(place).copied() else {
            return;
        };
        let Some(frame) = packet.frames.only() else {
            return;
        };

        if let FramesInPacket::Part(whole) = frames_in_packet(codec, frame) {
            self.left_out_bytes[place] += (frame.len() - whole.len()) as u64;
            packet.frames = Frames::one(&frame[whole]);
        }
    }

    /// Cuts `packet`, the next packet of the pipe's track at `place`, to the
    /// whole frames in it (`cut_to_whole_frames`), and the tags at the end
    /// of a FLAC file off it (`FlacEndTags::cut_off`). Times it as
    /// `time_of` does, and counts it. A counted frame lasts what mkvmerge
    /// gives it
    pub(super) fn count(&mut self, place: usize, packet: &mut Packet<'_>) -> Result<(), MuxError> {
        self.cut_to_whole_frames(place, packet);
        if let Some(Some(tags)) = self.end_tags.get_mut(place) {
            tags.cut_off(packet)?;
        }
        packet.time = self.time_of(place, packet.time)?;
        let Some(Clock::Counted {
            framing,
            given,
            written,
            ..
        }) = self.clocks.get_mut(place)
        else {
            return Ok(());
        };

        let before = *given;
        *given += 1;
        *written += 1;
        // mkvmerge gives a frame the DefaultDuration, or the frame's length
        // where it states none. A FLAC or a WavPack frame states its own
        // length. A TTA file's header states the length of the last frame
        let mut frames = packet.frames.iter();
        let first = frames.next().unwrap_or_default();
        let stated = (framing.stated_by).and_then(|by| Some((by.samples(first)?, by.rounding())));
        let short_tta = (framing.tta_samples).filter(|samples| *given * framing.samples > *samples);
        let lasts = match (stated, short_tta) {
            (_, Some(samples)) => tta_last_frame_nanos(samples, before, framing.rate),
            (Some((samples, rounding)), None) => nanos(samples, framing.rate, rounding),
            (None, None) => framing
                .default_duration
                .unwrap_or_else(|| nanos(framing.samples, framing.rate, Rounding::Down)),
        };
        packet.duration = Some(Duration::from_nanos(lasts));

        Ok(())
    }

    /// Fails where a track's FLAC file ends with tags, and no packet of
    /// ffmpeg's stream ended with the file's last bytes
    /// (`FlacEndTags::check_cut`). The read checks it at the stream's end
    pub(super) fn check_end_tags_cut(&self) -> Result<(), MuxError> {
        let mut tags = self.end_tags.iter().flatten();

        tags.try_for_each(FlacEndTags::check_cut)
    }

    /// Whether the pipe's track at `place` holds its next packet: PCM, which
    /// is cut into blocks, and a first frame whose time is not known yet
    /// (`HeldStart`)
    pub(super) fn holds(&self, place: usize) -> bool {
        let start = self.starts.get(place).and_then(Option::as_ref);

        matches!(self.clocks.get(place), Some(Clock::Blocked(_)))
            || start.is_some_and(HeldStart::holds)
    }

    /// Takes `packet`, the next packet of the pipe's track at `place`, into
    /// what the track holds (`holds`). The output has the packet at `time`.
    /// `restated` says that the output states the track's DefaultDuration
    /// in place of ffmpeg's
    pub(super) fn take(
        &mut self,
        place: usize,
        time: Duration,
        packet: &Packet<'_>,
        restated: bool,
    ) {
        let mut packet = *packet;
        packet.time = time;
        let start = self.starts.get(place).and_then(Option::as_ref);
        if !start.is_some_and(HeldStart::holds) {
            self.time_pcm(place, time);
            self.take_pcm(place, &packet);
            return;
        }

        self.cut_to_whole_frames(place, &mut packet);
        if restated {
            last_by_the_restated_default(&mut packet);
        }
        if let Some(Some(start)) = self.starts.get_mut(place) {
            start.take(&packet);
        }
    }

    /// Takes `time` as where the output has the next packet of the pipe's
    /// track at `place`, PCM (`PcmBlocks::time_next`). The samples of the
    /// packet that lie over the PCM before it are left out
    fn time_pcm(&mut self, place: usize, time: Duration) {
        if let Some(Clock::Blocked(blocks)) = self.clocks.get_mut(place) {
            blocks.time_next(time);
        }
    }

    /// Gives the PCM that a track of PCM holds as a short block next, where
    /// `time`, the time of the pipe's next packet, lies more than a second
    /// past the blocks the track has given (`PcmBlocks::end_held_behind`).
    /// The pipe's next packet is of the track at `place`. Where that track is
    /// PCM and the packet lies after a gap in it, the PCM held of the track
    /// goes out as a short block next (`PcmBlocks::end_before_a_gap`). Gives
    /// whether it does.
    ///
    /// Gives a track's first frames held at the times they have, where
    /// `time` lies more than 2 s past them (`HeldStart::end_held_behind`)
    pub(super) fn end_held_behind(&mut self, place: usize, time: Duration) -> bool {
        for clock in &mut self.clocks {
            if let Clock::Blocked(blocks) = clock {
                blocks.end_held_behind(time);
            }
        }
        for start in self.starts.iter_mut().flatten() {
            start.end_held_behind(time);
        }

        match self.clocks.get_mut(place) {
            Some(Clock::Blocked(blocks)) => blocks.end_before_a_gap(time),
            _ => false,
        }
    }

    /// Takes `packet` of the pipe's track at `place`, PCM, into the
    /// track's blocks. A WAV file's PCM has no gap, and ffmpeg times each
    /// packet by where its samples lie in the file
    fn take_pcm(&mut self, place: usize, packet: &Packet<'_>) {
        if let Some(Clock::Blocked(blocks)) = self.clocks.get_mut(place) {
            for frame in packet.frames.iter() {
                blocks.take(frame);
            }
        }
    }

    /// The place of the pipe's track whose block of PCM or first frame held
    /// is there to give next, and where it starts. `the_end` says that the
    /// pipe has no more packets
    pub(super) fn next_block(&self, the_end: bool) -> Option<(usize, Duration)> {
        let mut places = self.clocks.iter().zip(&self.starts).enumerate();

        places.find_map(|(place, (clock, start))| match clock {
            Clock::Blocked(blocks) => Some((place, blocks.next_time(the_end)?)),
            Clock::Piped | Clock::Counted { .. } => {
                Some((place, start.as_ref()?.next_time(the_end)?))
            }
        })
    }

    /// The block of PCM or the first frame held of the pipe's track at
    /// `place`, where it is there to give
    pub(super) fn give_block(&mut self, place: usize, the_end: bool) -> Option<Packet<'_>> {
        match self.clocks.get_mut(place)? {
            Clock::Blocked(blocks) => blocks.next_block(the_end),
            Clock::Piped | Clock::Counted { .. } => {
                self.starts.get_mut(place)?.as_mut()?.give(the_end)
            }
        }
    }

    /// A warning for each track of the pipe that bytes were left out of,
    /// which hold no whole frame, and for each track of PCM whose packets
    /// lay over the PCM before them. A warning too for each FLAC file whose
    /// last frame was cut where its tags state another length
    /// (`FlacEndTags::cut_off`). `labels` names the tracks as the job's
    /// messages name them
    pub(super) fn take_warnings(&mut self, labels: &[String]) -> Vec<String> {
        let tracks = labels
            .iter()
            .zip(&self.framed)
            .zip(&mut self.left_out_bytes);
        let warnings = tracks.filter_map(|((label, codec), left_out)| {
            let bytes = std::mem::take(left_out);
            let codec = codec.filter(|_| bytes > 0)?;
            Some(format!(
                "track {label}: {bytes} bytes of the source hold no {} frame, and are left out",
                codec.name()
            ))
        });
        let starts = labels.iter().zip(&mut self.starts);
        let dropped = starts.filter_map(|(label, start)| start.as_mut()?.take_warning(label));
        let clocks = labels.iter().zip(&mut self.clocks);
        let overlaps = clocks.filter_map(|(label, clock)| {
            let Clock::Blocked(blocks) = clock else {
                return None;
            };
            let overlaps = blocks.take_overlaps()?;
            let packets = match overlaps.packets {
                1 => "1 packet".to_owned(),
                count => format!("{count} packets"),
            };
            Some(format!(
                "track {label}: {packets} of PCM lay over the PCM before, the first at {:.3} s. \
                 The samples that lay over it are left out, {:.3} s in all",
                overlaps.first.as_secs_f64(),
                overlaps.left_out.as_secs_f64()
            ))
        });
        let tagged = labels.iter().zip(&mut self.end_tags);
        let tags_cut = tagged.filter_map(|(label, tags)| tags.as_mut()?.take_warning(label));

        (warnings.chain(dropped).chain(overlaps).chain(tags_cut)).collect()
    }
}
