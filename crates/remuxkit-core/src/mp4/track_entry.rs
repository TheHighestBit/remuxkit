use muxkit::ebml::{write_element, write_uint};
use muxkit::id;
use muxkit::{BlockAdditionMapping, MappingEdits};

use super::entry::{AudioFacts, Colour, MatroskaEntry, MediaFacts, VideoFacts, specified_colour};
use crate::languages::{self, LanguageTag};
use crate::probe::ProjectionPose;

/// Matroska's Range of limited and of full range video
const BROADCAST_RANGE: u64 = 1;
const FULL_RANGE: u64 = 2;

/// The language of a track whose `mdhd` names none Matroska reads. A
/// TrackEntry without Language is English
const UNDETERMINED: &str = "und";

/// The rate Opus counts its pre-skip at, whatever rate its input had (RFC
/// 7845, 5.1)
const OPUS_RATE: u64 = 48_000;

/// What an Opus decoder has to decode ahead of a place it seeks to: 80 ms,
/// in nanoseconds (RFC 7845, 4.6)
const OPUS_SEEK_PRE_ROLL: u64 = 80_000_000;

const NANOS_PER_SECOND: u64 = 1_000_000_000;

impl MatroskaEntry {
    /// The data of a TrackEntry of the entry as track `number`, as the
    /// measure's feed copies a Matroska file's entry. It holds what
    /// mkvmerge writes of an MP4 track: the number, a UID, the type,
    /// lacing off, the language in both forms, the codec, the CodecDelay
    /// and the SeekPreRoll of Opus, a video track's frame duration, the
    /// Video or Audio master, and the mappings of the Dolby Vision record
    /// and of `hvcE`. The UID is the track_ID, which is never 0. A video's
    /// Colour also holds the Range an `nclx` states, which mkvmerge leaves
    /// out
    pub(crate) fn track_entry_data(&self, number: u64) -> Vec<u8> {
        self.track_entry_data_with(number, &MappingEdits::default())
    }

    /// `track_entry_data` with `mappings` made. The mappings of each type
    /// it removes are left out. Its added mappings follow the entry's own,
    /// after its MaxBlockAdditionID
    pub(crate) fn track_entry_data_with(&self, number: u64, mappings: &MappingEdits) -> Vec<u8> {
        let mut data = Vec::new();
        write_uint(&mut data, id::TRACK_NUMBER, number);
        write_uint(&mut data, id::TRACK_UID, self.track_id.into());
        write_uint(&mut data, id::TRACK_TYPE, self.track_type());
        write_uint(&mut data, id::FLAG_LACING, 0);
        let language = self.language.as_deref().unwrap_or(UNDETERMINED);
        let (iso_639_2, bcp_47) = language_forms(language);
        write_element(&mut data, id::LANGUAGE, iso_639_2.as_bytes());
        write_element(&mut data, id::CODEC_ID, self.codec_id.as_bytes());
        if let Some(pre_skip) = self.opus_pre_skip() {
            let delay = u64::from(pre_skip) * NANOS_PER_SECOND / OPUS_RATE;
            write_uint(&mut data, id::CODEC_DELAY, delay);
            write_uint(&mut data, id::SEEK_PRE_ROLL, OPUS_SEEK_PRE_ROLL);
        }

        if let Some(codec_private) = &self.codec_private {
            write_element(&mut data, id::CODEC_PRIVATE, codec_private);
        }

        if let MediaFacts::Video(video) = &self.media
            && let Some(duration) = video.frame_duration
        {
            write_uint(&mut data, id::DEFAULT_DURATION, duration);
        }

        write_element(&mut data, id::LANGUAGE_BCP47, bcp_47.as_bytes());
        match &self.media {
            MediaFacts::Video(video) => write_element(&mut data, id::VIDEO, &video_master(video)),
            MediaFacts::Audio(audio) => write_element(&mut data, id::AUDIO, &audio_master(audio)),
            MediaFacts::Subtitles => {}
        }

        let dolby_vision = self
            .dolby_vision
            .as_ref()
            .and_then(|record| record.mapping());
        let enhancement_layer =
            (self.enhancement_layer.as_ref()).map(|hvce| BlockAdditionMapping {
                id_value: None,
                name: None,
                id_type: u32::from_be_bytes(*b"hvcE").into(),
                extra_data: hvce.clone(),
            });
        let kept = (dolby_vision.iter().chain(&enhancement_layer))
            .filter(|mapping| !mappings.remove.contains(&mapping.id_type));
        for mapping in kept {
            mapping.write(&mut data);
        }

        if let Some(max) = mappings.max_block_addition_id {
            write_uint(&mut data, id::MAX_BLOCK_ADDITION_ID, max);
        }
        for mapping in &mappings.add {
            mapping.write(&mut data);
        }

        data
    }

    /// The samples an Opus track's decoder leaves out at its start: the
    /// pre-skip of its OpusHead, which follows the head's magic, version
    /// and channel count. `None` for another codec
    fn opus_pre_skip(&self) -> Option<u16> {
        let head = self.codec_private.as_deref()?;
        let pre_skip = head.get(10..)?.first_chunk()?;

        (self.codec_id == "A_OPUS").then(|| u16::from_le_bytes(*pre_skip))
    }
}

/// `code`, the language of an `mdhd`, as Language holds it and as
/// LanguageBCP47 does: the code of ISO 639-2 in its bibliographic form,
/// and the tag of RFC 5646 (RFC 9559, 5.1.4.1.19 and 5.1.4.1.20). German is
/// `ger` and `de`, whether the `mdhd` says `ger` or `deu`. A code that
/// names no language stands in both as it is
fn language_forms(code: &str) -> (String, String) {
    match LanguageTag::parse(languages::tag_for(code)) {
        Ok(tag) => (tag.legacy_code().to_owned(), tag.to_string()),
        Err(_) => (code.to_owned(), code.to_owned()),
    }
}

/// The data of a Video master: the pixel size, the display size of `tkhd`,
/// a Colour master of the `colr` values, and a Projection of the turn that
/// the `tkhd` matrix gives the picture
fn video_master(video: &VideoFacts) -> Vec<u8> {
    let mut master = Vec::new();
    write_uint(&mut master, id::PIXEL_WIDTH, video.width.into());
    write_uint(&mut master, id::PIXEL_HEIGHT, video.height.into());
    if let Some((width, height)) = video.display_size {
        write_uint(&mut master, id::DISPLAY_WIDTH, width.into());
        write_uint(&mut master, id::DISPLAY_HEIGHT, height.into());
    }

    if let Some(colour) = video.colour {
        write_element(&mut master, id::COLOUR, &colour_master(colour));
    }

    if let Some(pose) = video.pose {
        write_element(&mut master, id::PROJECTION, &projection_master(pose));
    }

    master
}

/// The data of a Projection master of `pose`: its yaw and its roll, each a
/// float of 4 bytes, as mkvmerge writes an MP4 track's. A value of 0 is the
/// element's default and is left out
fn projection_master(pose: ProjectionPose) -> Vec<u8> {
    let mut fields = Vec::new();
    let poses = [
        (id::PROJECTION_POSE_YAW, pose.yaw),
        (id::PROJECTION_POSE_ROLL, pose.roll),
    ];
    for (field_id, degrees) in poses {
        if degrees != 0.0 {
            write_element(&mut fields, field_id, &(degrees as f32).to_be_bytes());
        }
    }

    fields
}

/// The data of a Colour master. A value the `colr` leaves unspecified is
/// left out, and so is a Range that `nclc` does not state
fn colour_master(colour: Colour) -> Vec<u8> {
    let mut fields = Vec::new();
    let mut value = |field_id, value: u16| {
        if let Some(value) = specified_colour(value) {
            write_uint(&mut fields, field_id, value);
        }
    };
    value(id::MATRIX_COEFFICIENTS, colour.matrix);
    value(id::TRANSFER_CHARACTERISTICS, colour.transfer);
    value(id::PRIMARIES, colour.primaries);
    if let Some(full) = colour.full_range {
        let range = if full { FULL_RANGE } else { BROADCAST_RANGE };
        write_uint(&mut fields, id::RANGE, range);
    }

    fields
}

/// The data of an Audio master: the rate, the rate SBR puts out, the
/// channels and the bit depth
fn audio_master(audio: &AudioFacts) -> Vec<u8> {
    let mut master = Vec::new();
    let rate = audio.sampling_frequency.to_be_bytes();
    write_element(&mut master, id::SAMPLING_FREQUENCY, &rate);
    if let Some(output_rate) = audio.output_sampling_frequency {
        let output_rate = output_rate.to_be_bytes();
        write_element(&mut master, id::OUTPUT_SAMPLING_FREQUENCY, &output_rate);
    }
    write_uint(&mut master, id::CHANNELS, audio.channels.into());
    if let Some(bits) = audio.bit_depth {
        write_uint(&mut master, id::BIT_DEPTH, bits.into());
    }

    master
}
