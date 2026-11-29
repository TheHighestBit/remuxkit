use muxkit::ebml::{write_element, write_uint};
use muxkit::id;
use muxkit::{BlockAdditionMapping, MappingEdits};

use super::entry::{AudioFacts, Colour, MatroskaEntry, MediaFacts, VideoFacts, specified_colour};

/// Matroska's Range of limited and of full range video
const BROADCAST_RANGE: u64 = 1;
const FULL_RANGE: u64 = 2;

/// The language of a track whose `mdhd` names none Matroska reads. A
/// TrackEntry without Language is English
const UNDETERMINED: &str = "und";

impl MatroskaEntry {
    /// The data of a TrackEntry of the entry as track `number`, as the
    /// measure's feed copies a Matroska file's entry. It holds what
    /// mkvmerge writes of an MP4 track: the number, a UID, the type,
    /// lacing off, the language in both forms, the codec, a video track's
    /// frame duration, the Video or Audio master, and the mappings of the
    /// Dolby Vision record and of `hvcE`. The UID is the track_ID, which
    /// is never 0. A video's Colour also holds the Range an `nclx` states,
    /// which mkvmerge leaves out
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
        write_element(&mut data, id::LANGUAGE, language.as_bytes());
        write_element(&mut data, id::CODEC_ID, self.codec_id.as_bytes());
        if let Some(codec_private) = &self.codec_private {
            write_element(&mut data, id::CODEC_PRIVATE, codec_private);
        }

        if let MediaFacts::Video(video) = &self.media
            && let Some(duration) = video.frame_duration
        {
            write_uint(&mut data, id::DEFAULT_DURATION, duration);
        }

        write_element(&mut data, id::LANGUAGE_BCP47, language.as_bytes());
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
}

/// The data of a Video master: the pixel size, the display size of `tkhd`,
/// and a Colour master of the `colr` values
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

    master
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

/// The data of an Audio master: the rate, the channels and the bit depth
fn audio_master(audio: &AudioFacts) -> Vec<u8> {
    let mut master = Vec::new();
    let rate = audio.sampling_frequency.to_be_bytes();
    write_element(&mut master, id::SAMPLING_FREQUENCY, &rate);
    write_uint(&mut master, id::CHANNELS, audio.channels.into());
    if let Some(bits) = audio.bit_depth {
        write_uint(&mut master, id::BIT_DEPTH, bits.into());
    }

    master
}
