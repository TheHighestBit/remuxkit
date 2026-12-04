use std::num::NonZeroU64;
use std::path::Path;
use std::time::Duration;

use muxkit::ebml::{children, write_element};
use muxkit::{Language, Packet, PacketBuf, Tags, TrackEntry, Warning, id};

use super::MuxError;
use super::flac_frame_numbers::FlacFrameNumbers;
use super::ogg_tags::{name_of_comments, tags_of_comments};
use super::piped_sound::{flac_frame_samples, rate_of};
use super::vorbis_times::VorbisTimes;
use crate::opus_packet::{opus_input_rate, opus_packet_samples};
use crate::probe::{comments_of_header, first_packets_of_file};
use crate::vorbis_headers::VorbisHeaders;

/// The nanoseconds of a second
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// The rate an Opus stream counts its samples at (RFC 7845, 4)
const OPUS_RATE: u64 = 48_000;

/// How far ffmpeg's time of an Opus packet may lie from the packet's
/// count. ffmpeg's stream counts in whole milliseconds. It rounds the time of
/// an Opus packet less the pre-skip, and adds the pre-skip rounded
/// (`libavformat/matroskaenc.c`). Each rounding moves the time by half a
/// millisecond at the most [measured: 1.0 ms]
const COUNT_HELD_TO: Duration = Duration::from_millis(1);

/// How far ffmpeg's time of a FLAC frame may lie from the samples of the
/// frames before it. ffmpeg's Ogg muxer writes each page's granule position
/// from times in whole milliseconds. A copy of FLAC out of Matroska then lies
/// a few milliseconds off the count [measured: up to 9 ms]. A file whose
/// pages count the stream from another start than its frames lies further.
/// mkvmerge times such a file by its pages
const FLAC_COUNT_HELD_TO: Duration = Duration::from_millis(100);

/// The packets up to an Opus or a Vorbis stream's comment header: the
/// identification header and the comment header (RFC 7845, 3, and the
/// Vorbis I specification, 4.2)
const UP_TO_THE_COMMENTS: usize = 2;

/// The header packets of an Opus stream: the identification header and the
/// comment header (RFC 7845, 3)
const OPUS_HEADER_PACKETS: u64 = 2;

/// The header packets of a Vorbis stream: the identification header, the
/// comment header and the setup header (the Vorbis I specification, 4.2)
const VORBIS_HEADER_PACKETS: u64 = 3;

/// The SamplingFrequency of an Audio master that states none, in Hz (RFC
/// 9559, 5.1.4.1.29.1)
const DEFAULT_SAMPLING_FREQUENCY: u64 = 8000;

/// How the first packet of a FLAC stream in Ogg starts: 0x7F and `FLAC`
/// (FLAC's Ogg mapping)
const OGG_FLAC_START: &[u8] = b"\x7FFLAC";

/// The bytes of the first packet of a FLAC stream in Ogg ahead of its
/// `fLaC` marker: the start, a major and a minor version, and a count of
/// header packets. mkvmerge's CodecPrivate starts after them
/// (`src/input/r_ogm_flac.cpp`)
const OGG_FLAC_HEAD_BYTES: usize = 9;

/// The bytes of FLAC's `fLaC` marker
const FLAC_MARKER_BYTES: usize = 4;

/// The flag of the last metadata block, in a FLAC block header's first byte
const FLAC_LAST_BLOCK: u8 = 0x80;

/// The language of a track whose language is not known, in ISO 639-2 and in
/// BCP 47
const UNDETERMINED: &str = "und";

/// The codec of the stream of an Ogg file that the pipe carries
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OggCodec {
    Opus,
    Flac,
    Vorbis,
}

impl OggCodec {
    /// The codec of the CodecID `codec_id`. `None` for one the pipe does not
    /// carry from an Ogg file
    fn of_codec_id(codec_id: &[u8]) -> Option<OggCodec> {
        match codec_id.strip_suffix(b"\0").unwrap_or(codec_id) {
            b"A_OPUS" => Some(OggCodec::Opus),
            b"A_FLAC" => Some(OggCodec::Flac),
            b"A_VORBIS" => Some(OggCodec::Vorbis),
            _ => None,
        }
    }
}

/// The packet the read holds ahead, as the output takes it
struct Held {
    packet: PacketBuf,
    time: Duration,
    lasts: Duration,
    discard_padding: Option<i64>,
}

/// The read of the one track of an Ogg file through ffmpeg's pipe.
///
/// Each packet lies at the samples of the packets before it, from 0, as
/// mkvmerge times an Opus or a Vorbis stream. The read holds each packet one
/// ahead, so that the last block of the track states its duration, as
/// mkvmerge writes it.
///
/// An Opus or a Vorbis stream's entry and its tags are those mkvmerge writes
/// of the stream's headers and comments. A FLAC stream's entry takes the
/// CodecPrivate mkvmerge writes, and no name, language or tags of its
/// comments, as mkvmerge reads none of them
pub(super) struct OggTrack {
    codec: OggCodec,
    /// The rate the stream counts its samples at, in Hz
    rate: u64,
    /// The tags mkvmerge writes of the stream's comments
    tags: Option<Tags>,
    /// The count of a Vorbis stream's packets
    vorbis: Option<VorbisTimes>,
    /// The hold of a FLAC stream's frames to their numbers
    flac_numbers: Option<FlacFrameNumbers>,
    /// The header packets of the stream, which ffmpeg's stream does not give
    header_packets: u64,
    /// The packets that end in the file's pages, header packets among them,
    /// as the probe counted them
    packets_in_pages: Option<u64>,
    /// The samples of the packets read so far
    samples: u64,
    /// The packets read so far
    packets: u64,
    held: Option<Held>,
    /// The buffer of the packet given last. The next packet read ahead is
    /// held in it
    room: PacketBuf,
}

/// The bytes of the one frame of `packet`, of the pipe's Ogg track
fn only_frame<'a>(packet: &Packet<'a>) -> Result<&'a [u8], MuxError> {
    let frame = packet.frames.only();

    frame.ok_or_else(|| MuxError::Failed("ffmpeg's stream has a lace of an Ogg stream".to_owned()))
}

/// `samples` at `rate`, in nanoseconds, cut down
fn nanos_of(samples: u64, rate: u64) -> u64 {
    let nanos = u128::from(samples) * u128::from(NANOS_PER_SECOND) / u128::from(rate);

    u64::try_from(nanos).unwrap_or(u64::MAX)
}

/// The DiscardPadding mkvmerge writes where ffmpeg writes `written`, in
/// nanoseconds, of an Opus packet. ffmpeg rounds the samples it cuts to the
/// nearest nanosecond (`av_rescale_q`). mkvmerge takes the time of the last
/// page's granule position, cut down, from the time of the samples, so the
/// padding rounds up (`src/input/r_ogm.cpp`). A padding that is not
/// positive stays as it is
fn opus_discard_padding(written: i64) -> i64 {
    let Ok(nanos) = u64::try_from(written) else {
        return written;
    };
    let nanos = u128::from(nanos);
    let (rate, second) = (u128::from(OPUS_RATE), u128::from(NANOS_PER_SECOND));
    let samples = (2 * nanos * rate + second) / (2 * second);

    i64::try_from((samples * second).div_ceil(rate)).unwrap_or(written)
}

/// `entry` with `rate` as the SamplingFrequency of its Audio master
fn with_sampling_frequency(entry: &mut TrackEntry, rate: u32) -> Result<(), muxkit::Error> {
    let audio = entry.child(id::AUDIO).unwrap_or_default();
    let mut master = Vec::with_capacity(audio.len());
    for child in children(audio)? {
        match child.header.id {
            id::SAMPLING_FREQUENCY => {}
            _ => master.extend_from_slice(child.bytes),
        }
    }
    write_element(
        &mut master,
        id::SAMPLING_FREQUENCY,
        &f64::from(rate).to_be_bytes(),
    );
    entry.set_child(id::AUDIO, Some(&master));

    Ok(())
}

/// The SamplingFrequency of `entry`, in Hz, where it is a whole number. An
/// entry that states none is at Matroska's default. The read of the pipe
/// leaves a SamplingFrequency of the default out of the entry, as mkvmerge
/// writes it
fn sampling_frequency_of(entry: &TrackEntry) -> Result<Option<u64>, muxkit::Error> {
    let audio = entry.child(id::AUDIO).unwrap_or_default();
    let fields = children(audio)?;
    let stated = fields
        .iter()
        .any(|field| field.header.id == id::SAMPLING_FREQUENCY);

    Ok(match stated {
        true => rate_of(entry),
        false => Some(DEFAULT_SAMPLING_FREQUENCY),
    })
}

/// The number of header packets among `packets`, the first packets of a
/// FLAC stream in Ogg: each packet up to the one whose metadata block is
/// marked last. The first packet holds the STREAMINFO block behind the
/// `fLaC` marker, and each packet after it one more block (FLAC's Ogg
/// mapping). `None` where no block among them is marked last
fn flac_header_packets(packets: &[Vec<u8>]) -> Option<usize> {
    let block_header = |nth: usize, packet: &Vec<u8>| match nth {
        0 => packet.get(OGG_FLAC_HEAD_BYTES + FLAC_MARKER_BYTES).copied(),
        _ => packet.first().copied(),
    };
    let mut headers = packets
        .iter()
        .enumerate()
        .map(|(nth, packet)| block_header(nth, packet));
    let last = headers.position(|header| header.is_none_or(|header| header & FLAC_LAST_BLOCK != 0));

    last.map(|last| last + 1)
}

/// The CodecPrivate mkvmerge writes of `packets`, the first packets of a
/// FLAC stream in Ogg: the first packet from its `fLaC` marker on, then each
/// header packet after it (`flac_header_packets`) as it is
/// (`src/input/r_ogm_flac.cpp`)
fn flac_codec_private(packets: &[Vec<u8>]) -> Result<Vec<u8>, muxkit::Error> {
    let first = packets
        .first()
        .filter(|first| first.starts_with(OGG_FLAC_START));
    let stream_info = first.and_then(|first| first.get(OGG_FLAC_HEAD_BYTES..));
    let headers = flac_header_packets(packets);
    let (Some(stream_info), Some(headers)) = (stream_info, headers) else {
        let reason = "the header packets of the Ogg file's FLAC stream do not read as FLAC's Ogg \
                      mapping has them";
        return Err(muxkit::Error::Format(reason.to_owned()));
    };

    let mut private = stream_info.to_vec();
    for block in &packets[1..headers] {
        private.extend_from_slice(block);
    }

    Ok(private)
}

impl OggTrack {
    /// The read of the Ogg file at `path`, whose one stream the pipe carries
    /// as the track of `entry`. `uid` is the TrackUID ffmpeg gave the track,
    /// which the tags name it by. `packets_in_pages` is the probe's count of
    /// the packets that end in the file's pages.
    ///
    /// An Opus entry takes the input sample rate its OpusHead states as its
    /// SamplingFrequency, as mkvmerge writes it. A rate of 0 says the rate
    /// is not known (RFC 7845, 5.1). The entry then keeps ffmpeg's 48 kHz.
    /// RFC 9559, 5.1.4.1.29.1, has the element above 0, where mkvmerge
    /// writes 0.
    ///
    /// `None` for a codec the pipe does not carry from an Ogg file
    pub(super) fn new(
        entry: &mut TrackEntry,
        uid: Option<u64>,
        path: &Path,
        packets_in_pages: Option<NonZeroU64>,
    ) -> Result<Option<OggTrack>, muxkit::Error> {
        let codec_id = entry.child(id::CODEC_ID).unwrap_or_default();
        let Some(codec) = OggCodec::of_codec_id(codec_id) else {
            return Ok(None);
        };

        let not_read = |error: std::io::Error| {
            muxkit::Error::Format(format!(
                "the header packets of the Ogg file do not read: {error}"
            ))
        };
        let vorbis = match codec {
            OggCodec::Vorbis => {
                let private = entry.codec_private().unwrap_or_default();
                let headers = VorbisHeaders::parse(private).map_err(|reason| {
                    muxkit::Error::Format(format!("the Ogg file's Vorbis stream {reason}"))
                })?;
                Some(VorbisTimes::new(Box::new(headers)))
            }
            OggCodec::Opus | OggCodec::Flac => None,
        };
        let (tags, header_packets) = match codec {
            OggCodec::Opus | OggCodec::Vorbis => {
                let read_on = |packets: &[Vec<u8>]| packets.len() < UP_TO_THE_COMMENTS;
                let headers = first_packets_of_file(path, read_on).map_err(not_read)?;
                let opus_rate = entry.codec_private().and_then(opus_input_rate);
                if let Some(rate) = opus_rate.filter(|_| codec == OggCodec::Opus) {
                    with_sampling_frequency(entry, rate)?;
                }
                let comments = headers.get(1).and_then(|packet| comments_of_header(packet));
                let comments = comments.unwrap_or_default();
                entry.set_name(name_of_comments(&comments).as_deref());
                let tags = uid.and_then(|uid| tags_of_comments(&comments, uid));
                let header_packets = match codec {
                    OggCodec::Vorbis => VORBIS_HEADER_PACKETS,
                    _ => OPUS_HEADER_PACKETS,
                };

                (tags, header_packets)
            }
            OggCodec::Flac => {
                let read_on = |packets: &[Vec<u8>]| flac_header_packets(packets).is_none();
                let headers = first_packets_of_file(path, read_on).map_err(not_read)?;
                entry.set_codec_private(Some(&flac_codec_private(&headers)?));
                entry.set_name(None);
                entry.set_language(&Language {
                    iso_639_2: UNDETERMINED.to_owned(),
                    bcp47: UNDETERMINED.to_owned(),
                });
                let header_packets = flac_header_packets(&headers).unwrap_or_default();

                (None, header_packets as u64)
            }
        };

        let rate = match (&vorbis, codec) {
            (Some(vorbis), _) => Some(vorbis.rate()),
            (None, OggCodec::Opus) => Some(OPUS_RATE),
            (None, OggCodec::Flac | OggCodec::Vorbis) => sampling_frequency_of(entry)?,
        };
        let Some(rate) = rate.filter(|rate| *rate > 0) else {
            let reason = "the entry of the Ogg file's stream states no sampling frequency";
            return Err(muxkit::Error::Format(reason.to_owned()));
        };

        Ok(Some(OggTrack {
            codec,
            rate,
            tags,
            vorbis,
            flac_numbers: (codec == OggCodec::Flac).then(FlacFrameNumbers::default),
            header_packets,
            packets_in_pages: packets_in_pages.map(NonZeroU64::get),
            samples: 0,
            packets: 0,
            held: None,
            room: PacketBuf::default(),
        }))
    }

    /// The tags mkvmerge writes of the stream's comments
    pub(super) fn tags(&self) -> Option<&Tags> {
        self.tags.as_ref()
    }

    /// Whether `met`, a warning of the read of ffmpeg's stream, is of a
    /// packet of a Vorbis stream that lies before 0. The read takes each
    /// packet of a Vorbis stream at mkvmerge's count, whatever time ffmpeg's
    /// stream gives it (`VorbisTimes`). ffmpeg counts each packet back from
    /// the granule position of its page (`vorbis_packet`,
    /// `libavformat/oggparsevorbis.c`). That puts packet 0 before 0, and the
    /// first packets of a file cut ahead of its first page's end
    pub(super) fn takes_a_start_before_0(&self, met: &Warning) -> bool {
        matches!(met, Warning::BeforeStart { .. }) && self.vorbis.is_some()
    }

    /// Whether the read holds a packet ahead
    pub(super) fn holds_a_packet(&self) -> bool {
        self.held.is_some()
    }

    /// The time of the packet the read holds ahead
    pub(super) fn time_ahead(&self) -> Option<Duration> {
        self.held.as_ref().map(|held| held.time)
    }

    /// Reads `packet`, the next packet of ffmpeg's stream, ahead. It lies at
    /// the samples of the packets before it.
    ///
    /// ffmpeg's stream has an Opus packet at the time the file's granule
    /// positions give it. mkvmerge follows them too. The read fails where
    /// that time lies more than a millisecond from the count. The file then
    /// has a hole, or does not start at its start.
    ///
    /// A FLAC frame is held to the number its header states
    /// (`FlacFrameNumbers`). The read fails where ffmpeg's time of the frame
    /// lies more than `FLAC_COUNT_HELD_TO` from the count. The file's pages
    /// then count the stream from another start than its frames. mkvmerge
    /// reads no granule position of a Vorbis stream, and the read holds none
    pub(super) fn read_ahead(&mut self, packet: &Packet<'_>) -> Result<(), MuxError> {
        let frame = only_frame(packet)?;
        // a Vorbis stream, and it alone, has its count
        let samples = match &mut self.vorbis {
            Some(vorbis) => (vorbis.count(frame, self.samples)).map_err(MuxError::Failed)?,
            None if self.codec == OggCodec::Opus => {
                opus_packet_samples(frame).map_err(MuxError::Failed)?.into()
            }
            None => flac_frame_samples(frame).ok_or_else(|| {
                let reason = format!("the header of FLAC frame {} does not read", self.packets);
                MuxError::Failed(reason)
            })?,
        };
        if let Some(numbers) = &mut self.flac_numbers {
            numbers.hold(frame, samples).map_err(MuxError::Failed)?;
        }
        let rate = self.rate;
        let time = Duration::from_nanos(nanos_of(self.samples, rate));
        let off = packet.time.abs_diff(time);
        if self.codec == OggCodec::Opus && off > COUNT_HELD_TO {
            return Err(MuxError::Failed(format!(
                "packet {} of the Ogg file lies at {:?} in ffmpeg's stream, where the samples of \
                 the packets before it end at {time:?}. The file's granule positions step",
                self.packets, packet.time
            )));
        }
        if self.codec == OggCodec::Flac && off > FLAC_COUNT_HELD_TO {
            return Err(MuxError::Failed(format!(
                "the Ogg file's pages count its FLAC stream from another start than its frames: \
                 frame {} lies at {:?} in ffmpeg's stream, where the frames before it end at \
                 {time:?}",
                self.packets, packet.time
            )));
        }

        let mut lasts = Duration::from_nanos(nanos_of(samples, rate));
        // mkvmerge cuts no samples off a Vorbis stream's last packet. ffmpeg's
        // Ogg reader cuts none off a FLAC stream (`libavformat/oggdec.c`)
        let discard_padding = match self.codec {
            OggCodec::Opus => packet.discard_padding.map(opus_discard_padding),
            OggCodec::Flac | OggCodec::Vorbis => None,
        };
        if let Some(padding) = discard_padding.and_then(|padding| u64::try_from(padding).ok()) {
            lasts = lasts.saturating_sub(Duration::from_nanos(padding));
        }
        let mut packet_buf = std::mem::take(&mut self.room);
        packet_buf.hold(packet);
        self.held = Some(Held {
            packet: packet_buf,
            time,
            lasts,
            discard_padding,
        });
        self.samples += samples;
        self.packets += 1;

        Ok(())
    }

    /// The packet read ahead, as the output takes it. `the_end` says that
    /// no packet follows it. mkvmerge states the duration of a block that
    /// cuts samples off its end, and of the track's last block
    pub(super) fn take(&mut self, the_end: bool) -> Option<Packet<'_>> {
        let held = self.held.take()?;
        self.room = held.packet;
        let mut packet = self.room.as_packet();
        packet.time = held.time;
        packet.duration = Some(held.lasts);
        packet.discard_padding = held.discard_padding;
        packet.keep_duration = the_end || held.discard_padding.is_some();

        Some(packet)
    }

    /// Fails where ffmpeg's stream gave another number of packets than the
    /// file's pages end after the stream's header packets, as the probe
    /// counted them. ffmpeg leaves out a page whose CRC does not match
    /// (`libavformat/oggdec.c`). The read checks it at the stream's end
    pub(super) fn check_packets_given(&self) -> Result<(), MuxError> {
        let Some(in_pages) = self.packets_in_pages else {
            return Ok(());
        };

        let after_headers = in_pages.saturating_sub(self.header_packets);
        match self.packets == after_headers {
            true => Ok(()),
            false => Err(MuxError::Failed(format!(
                "ffmpeg's stream gave {} packets of the Ogg file, where its pages end \
                 {after_headers} after the stream's {} header packets",
                self.packets, self.header_packets
            ))),
        }
    }
}
