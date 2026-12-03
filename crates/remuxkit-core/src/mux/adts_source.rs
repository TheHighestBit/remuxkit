use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::time::Duration;

use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;
use muxkit::ebml::{write_element, write_uint};
use muxkit::{Packet, TrackEntry, id};

use super::MuxError;
use super::adts::{
    AFTER_A_TAG_BYTES, Configuration, Found, SAMPLING_FREQUENCIES, next_frame, tag_borne_out,
};
use crate::watched::{Watch, Watched};

/// The bytes read from the file at a time
const READ_BYTES: usize = 64 << 10;

/// The samples of an AAC frame. ADTS carries frames of 1024 samples alone
/// (ISO/IEC 13818-7, 6.2)
const SAMPLES_PER_FRAME: u128 = 1024;

const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// The TrackType of audio (RFC 9559, 5.1.4.1.3)
const AUDIO: u64 = 2;

/// The language of a track whose language is not known, in ISO 639-2 and
/// in BCP 47
const UNDETERMINED: &[u8] = b"und";

/// The SamplingFrequency and the Channels a reader takes where an entry
/// states none (RFC 9559, 5.1.4.1.29.1 and 5.1.4.1.29.3). mkvmerge leaves
/// out each that has its default
const DEFAULT_SAMPLING_FREQUENCY: u32 = 8000;
const DEFAULT_CHANNELS: u64 = 1;

/// The sampling frequency index of 24 kHz. mkvmerge takes an ADTS stream of
/// this rate or a lower one for HE-AAC, whose SBR doubles the rate. A lower
/// rate has a higher index
const INDEX_OF_24_KHZ: u8 = 6;

/// The audio object type of SBR (ISO/IEC 14496-3, table 1.1)
const SBR: u8 = 5;

/// The syncExtensionType that starts the statement of SBR at the end of an
/// AudioSpecificConfig. A decoder that knows no SBR reads the config up to
/// it (ISO/IEC 14496-3, 1.6.2.1)
const SYNC_EXTENSION_TYPE: u16 = 0x2B7;

/// The sampling frequency index that says the rate follows in 24 bits
const ESCAPED_RATE_INDEX: u8 = 15;

/// The channels of each channel configuration from 1 (ISO/IEC 14496-3,
/// table 1.19)
const CHANNELS: [u64; 7] = [1, 2, 3, 4, 5, 6, 8];

/// A bare ADTS file, as a reader of the mux: its one track of AAC, which
/// is the stream at index 0. Each frame goes out without its header as a
/// packet. Frame `n` lies at `n` × 1024 samples of the stream's rate, as
/// mkvmerge times it.
///
/// The file is read forward through a buffer. An ID3 tag ahead of a frame
/// and one at the file's end are passed over. So are bytes that hold no
/// frame, and the job warns of them. The letters `ID3` start a tag only
/// where a frame, another tag or the file's end lies at the tag's end.
/// The read seeks past a tag that the buffer does not hold
pub(super) struct AdtsTrack<'w, 'a> {
    file: Watched<'w, 'a>,
    /// What the file holds from where the read has come to, as far as it
    /// is read
    buffer: Vec<u8>,
    /// Where the bytes not yet taken start in `buffer`
    at: usize,
    /// Whether `buffer` holds the file to its end
    read_to_end: bool,
    configuration: Configuration,
    entry: TrackEntry,
    /// The raw data of the next frame in `buffer`, where it is found
    next: Option<Range<usize>>,
    /// The frames given
    frames: u64,
    ended: bool,
    /// The bytes passed over that hold no frame and no tag
    passed_over: u64,
    file_length: u64,
    warnings: Vec<String>,
}

impl<'w, 'a> AdtsTrack<'w, 'a> {
    /// The reader of `file`, `file_length` bytes long, which `watch` hears.
    /// It reads up to the first frame, whose header gives the entry.
    ///
    /// Fails for a file without a frame, and for one whose header leaves
    /// its channels to a program config element. mkvmerge refuses such a
    /// file too
    pub(super) fn open(
        file: File,
        file_length: u64,
        watch: &'w Watch<'a>,
    ) -> Result<AdtsTrack<'w, 'a>, MuxError> {
        let mut track = AdtsTrack {
            file: Watched::new(file, watch),
            buffer: Vec::with_capacity(2 * READ_BYTES),
            at: 0,
            read_to_end: false,
            configuration: Configuration {
                profile: 0,
                sampling_frequency_index: 0,
                channel_configuration: 0,
            },
            entry: TrackEntry::from_source(&[])?,
            next: None,
            frames: 0,
            ended: false,
            passed_over: 0,
            file_length,
            warnings: Vec::new(),
        };
        track.find_next(None)?;
        if track.next.is_none() {
            return Err(MuxError::Failed(
                "the source holds no ADTS frame".to_owned(),
            ));
        }
        if track.configuration.channel_configuration == 0 {
            return Err(MuxError::Failed(
                "the source's ADTS header names no channel configuration, and leaves the \
                 channels to a program config element in its frames"
                    .to_owned(),
            ));
        }

        track.entry = TrackEntry::from_source(&entry_data(track.configuration))?;

        Ok(track)
    }

    pub(super) fn entry(&self) -> &TrackEntry {
        &self.entry
    }

    pub(super) fn file_length(&self) -> u64 {
        self.file_length
    }

    pub(super) fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    /// The time of the packet `next_packet` gives next. `None` at the
    /// file's end
    pub(super) fn next_time(&mut self) -> Result<Option<Duration>, MuxError> {
        if self.next.is_none() && !self.ended {
            self.find_next(Some(self.configuration))?;
        }
        if self.next.is_none() {
            return Ok(None);
        }

        let rate = u128::from(self.configuration.sampling_frequency());
        let nanos = u128::from(self.frames) * SAMPLES_PER_FRAME * NANOS_PER_SECOND / rate;

        Ok(Some(Duration::from_nanos(nanos as u64)))
    }

    /// The next frame without its header. `None` at the file's end
    pub(super) fn next_packet(&mut self) -> Result<Option<Packet<'_>>, MuxError> {
        let Some(time) = self.next_time()? else {
            return Ok(None);
        };
        let Some(raw) = self.next.take() else {
            return Ok(None);
        };
        self.at = raw.end;
        self.frames += 1;
        let mut packet = Packet::new(time, &self.buffer[raw]);
        packet.keyframe = true;

        Ok(Some(packet))
    }

    /// Reads on to the next frame of `stream`, the configuration of the
    /// first frame. `None` ahead of the first frame, which gives the
    /// configuration. At the file's end there is no next frame
    fn find_next(&mut self, stream: Option<Configuration>) -> Result<(), MuxError> {
        loop {
            let rest = &self.buffer[self.at..];
            let found = next_frame(rest, self.read_to_end, stream);
            match found {
                Found::Frame { at, header } => {
                    self.pass_over(at);
                    if header.raw_data_blocks > 1 {
                        return Err(MuxError::Failed(format!(
                            "frame {} of the source holds {} raw data blocks of AAC, where a \
                             Matroska block holds one",
                            self.frames + 1,
                            header.raw_data_blocks
                        )));
                    }
                    let raw = header.raw_data();
                    self.configuration = header.configuration;
                    self.next = Some(self.at + raw.start..self.at + raw.end);
                    return Ok(());
                }
                Found::Tag { at, length } => {
                    self.pass_over(at);
                    self.at += length;
                }
                Found::TagPastTheBytes { at, length } => {
                    self.pass_over(at);
                    self.pass_over_a_tag_past_the_buffer(length, stream)?;
                }
                Found::Changed { header, .. } => {
                    return Err(MuxError::Failed(format!(
                        "the source's AAC changes from {} to {} after frame {}, and one track \
                         has one configuration",
                        described(self.configuration),
                        described(header.configuration),
                        self.frames
                    )));
                }
                Found::CutShort { at } => {
                    self.pass_over(at);
                    self.warnings
                        .push("the source ends inside a frame. Its track ends there".to_owned());
                    self.end();
                    return Ok(());
                }
                Found::End { at } => {
                    self.pass_over(at);
                    self.end();
                    return Ok(());
                }
                Found::More { at } => {
                    self.pass_over(at);
                    self.read_more()?;
                }
            }
        }
    }

    /// Takes the next `bytes` bytes of `buffer` as ones that hold no frame
    fn pass_over(&mut self, bytes: usize) {
        self.at += bytes;
        self.passed_over += bytes as u64;
    }

    /// Takes the ID3v2 tag whose header starts the bytes not yet taken, and
    /// which claims `length` bytes that reach past what `buffer` holds.
    /// Where a frame of `stream`, another tag or the file's end lies at that
    /// length, the read goes on there. Otherwise the tag's first letter is
    /// a byte that holds no frame
    fn pass_over_a_tag_past_the_buffer(
        &mut self,
        length: usize,
        stream: Option<Configuration>,
    ) -> Result<(), MuxError> {
        let read_to = self.file.stream_position()?;
        let tag_starts = read_to - (self.buffer.len() - self.at) as u64;
        let tag_ends = tag_starts + length as u64;
        if !self.tag_borne_out_at(tag_ends, stream)? {
            self.pass_over(1);
            return Ok(());
        }

        self.file.seek(SeekFrom::Start(tag_ends))?;
        self.buffer.clear();
        self.at = 0;

        Ok(())
    }

    /// Whether a frame of `stream`, another tag or the file's end lies at
    /// `place` of the file (`tag_borne_out`). The read goes back to where
    /// it was
    fn tag_borne_out_at(
        &mut self,
        place: u64,
        stream: Option<Configuration>,
    ) -> Result<bool, MuxError> {
        if place >= self.file_length {
            return Ok(place == self.file_length);
        }

        let read_to = self.file.stream_position()?;
        self.file.seek(SeekFrom::Start(place))?;
        let mut after = [0; AFTER_A_TAG_BYTES];
        let mut held = 0;
        while held < after.len() {
            match self.file.read(&mut after[held..])? {
                0 => break,
                read => held += read,
            }
        }
        self.file.seek(SeekFrom::Start(read_to))?;

        Ok(tag_borne_out(&after[..held], stream))
    }

    /// Drops what `buffer` holds ahead of the bytes not yet taken, and
    /// reads more of the file after them
    fn read_more(&mut self) -> Result<(), MuxError> {
        if self.read_to_end {
            return Ok(());
        }

        self.buffer.drain(..self.at);
        self.at = 0;
        let held = self.buffer.len();
        self.buffer.resize(held + READ_BYTES, 0);
        let read = self.file.read(&mut self.buffer[held..]);
        let read = read.inspect_err(|_| self.buffer.truncate(held))?;
        self.buffer.truncate(held + read);
        self.read_to_end = read == 0;

        Ok(())
    }

    /// Ends the track, and warns of the bytes passed over that hold no
    /// frame
    fn end(&mut self) {
        self.ended = true;
        self.next = None;
        let passed_over = std::mem::take(&mut self.passed_over);
        if passed_over > 0 {
            self.warnings.push(format!(
                "{passed_over} bytes of the source hold no ADTS frame, and are left out"
            ));
        }
    }
}

/// The rate and the channels of `configuration`, as a message names them
fn described(configuration: Configuration) -> String {
    let channels = CHANNELS.get(usize::from(configuration.channel_configuration).wrapping_sub(1));
    let channels = match channels {
        Some(1) => "1 channel".to_owned(),
        Some(count) => format!("{count} channels"),
        None => "channels a program config element names".to_owned(),
    };

    format!("{} Hz of {channels}", configuration.sampling_frequency())
}

/// The data of the TrackEntry of a stream of `configuration`, as mkvmerge
/// writes it: the number 1, the type, the language, the codec, the
/// AudioSpecificConfig, the duration of a frame, and the Audio master. The
/// plan gives the track its UID.
///
/// A frame lasts 1024 samples at the stream's rate, cut to a whole
/// nanosecond.
///
/// A stream of 24 kHz or less is HE-AAC to mkvmerge. Its entry states the
/// rate SBR puts out, twice the stream's
fn entry_data(configuration: Configuration) -> Vec<u8> {
    let rate = configuration.sampling_frequency();
    let frame_nanos = SAMPLES_PER_FRAME * NANOS_PER_SECOND / u128::from(rate);
    let mut audio = Vec::new();
    if rate != DEFAULT_SAMPLING_FREQUENCY {
        write_element(
            &mut audio,
            id::SAMPLING_FREQUENCY,
            &(rate as f32).to_be_bytes(),
        );
    }
    let channels = CHANNELS[usize::from(configuration.channel_configuration) - 1];
    if channels != DEFAULT_CHANNELS {
        write_uint(&mut audio, id::CHANNELS, channels);
    }
    if let Some(output_rate) = sbr_output_rate(configuration) {
        let output_rate = (output_rate as f32).to_be_bytes();
        write_element(&mut audio, id::OUTPUT_SAMPLING_FREQUENCY, &output_rate);
    }

    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_TYPE, AUDIO);
    write_element(&mut data, id::LANGUAGE, UNDETERMINED);
    write_element(&mut data, id::CODEC_ID, b"A_AAC");
    write_element(
        &mut data,
        id::CODEC_PRIVATE,
        &audio_specific_config(configuration),
    );
    write_uint(&mut data, id::DEFAULT_DURATION, frame_nanos as u64);
    write_element(&mut data, id::LANGUAGE_BCP47, UNDETERMINED);
    write_element(&mut data, id::AUDIO, &audio);

    data
}

/// The rate SBR puts out of a stream of `configuration`, where mkvmerge
/// takes the stream for HE-AAC
fn sbr_output_rate(configuration: Configuration) -> Option<u32> {
    let half_rate = configuration.sampling_frequency_index >= INDEX_OF_24_KHZ;

    half_rate.then(|| 2 * configuration.sampling_frequency())
}

/// The AudioSpecificConfig of a stream of `configuration` (ISO/IEC
/// 14496-3, 1.6.2.1). Its audio object type is the profile plus 1. Its
/// GASpecificConfig states frames of 1024 samples, no core coder and no
/// extension.
///
/// Where mkvmerge takes the stream for HE-AAC, the config ends with the
/// sync extension that states SBR at twice the stream's rate. A rate
/// without an index is written whole after the escape index
fn audio_specific_config(configuration: Configuration) -> Vec<u8> {
    let mut w = BitstreamIoWriter::with_capacity(8);
    let mut put = |bits: u32, value: u32| {
        w.write_var(bits, value)
            .expect("a writer of memory takes every bit")
    };
    put(5, u32::from(configuration.profile) + 1);
    put(4, configuration.sampling_frequency_index.into());
    put(4, configuration.channel_configuration.into());
    // frameLengthFlag, dependsOnCoreCoder, extensionFlag
    put(3, 0);
    if let Some(output_rate) = sbr_output_rate(configuration) {
        put(11, SYNC_EXTENSION_TYPE.into());
        put(5, SBR.into());
        // sbrPresentFlag
        put(1, 1);
        match SAMPLING_FREQUENCIES
            .iter()
            .position(|rate| *rate == output_rate)
        {
            Some(index) => put(4, index as u32),
            None => {
                put(4, ESCAPED_RATE_INDEX.into());
                put(24, output_rate);
            }
        }
    }

    w.byte_align().expect("a writer of memory takes every bit");
    w.into_inner()
}
