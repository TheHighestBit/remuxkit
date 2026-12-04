use std::time::Duration;

use muxkit::ebml::{children, read_uint, write_element, write_uint};
use muxkit::{Language, Packet, TrackEntry, id};

use super::vc1_private::restate_the_vc1_codec_private;
use crate::dovi::record_as_mkvmerge_writes_it;
use crate::languages;

/// The start code of an MPEG-1 or MPEG-2 sequence header (ISO/IEC 13818-2,
/// table 6-1)
const SEQUENCE_HEADER: [u8; 4] = [0, 0, 1, 0xB3];

/// The start code of an MPEG-2 extension (ISO/IEC 13818-2, table 6-1)
const EXTENSION: [u8; 4] = [0, 0, 1, 0xB5];

/// The extension_start_code_identifier of a sequence extension (ISO/IEC
/// 13818-2, table 6-2)
const SEQUENCE_EXTENSION_ID: u8 = 1;

/// The frame rates of frame_rate_code 1 to 8, each as frames over seconds
/// (ISO/IEC 13818-2, table 6-4)
pub(super) const FRAME_RATES: [(u64, u64); 8] = [
    (24_000, 1001),
    (24, 1),
    (25, 1),
    (30_000, 1001),
    (30, 1),
    (50, 1),
    (60_000, 1001),
    (60, 1),
];

/// The CodecIDs of the pictures whose CodecPrivate holds a sequence header
/// of ISO/IEC 11172-2 or ISO/IEC 13818-2
const MPEG_VIDEO_CODEC_IDS: [&str; 2] = ["V_MPEG1", "V_MPEG2"];

/// The CodecIDs of MPEG audio. The Matroska codec mapping names no
/// CodecPrivate for them
const MPEG_AUDIO_CODEC_IDS: [&str; 3] = ["A_MPEG/L1", "A_MPEG/L2", "A_MPEG/L3"];

/// The DisplayUnit that says the display size is not known (RFC 9559,
/// 5.1.4.1.28.14)
const UNKNOWN_DISPLAY_UNIT: u64 = 4;

/// The nanoseconds of a second
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// The language of a track whose language is not known, in ISO 639-2 and
/// in BCP 47
const UNDETERMINED: &str = "und";

/// The DisplayUnit of a display size that is a ratio (RFC 9559,
/// 5.1.4.1.28.14)
const DISPLAY_ASPECT_RATIO: u64 = 3;

/// The flags of an entry. ffmpeg writes them by what its reader makes of
/// the file, and the plan sets each one the output has
const FLAGS: [id::Id; 7] = [
    id::FLAG_DEFAULT,
    id::FLAG_FORCED,
    id::FLAG_HEARING_IMPAIRED,
    id::FLAG_VISUAL_IMPAIRED,
    id::FLAG_TEXT_DESCRIPTIONS,
    id::FLAG_ORIGINAL,
    id::FLAG_COMMENTARY,
];

/// The CodecIDs of audio whose entry states a bit depth, as mkvmerge writes
/// it: PCM, and the codecs that keep every bit but TrueHD, MLP and ALAC
/// [measured]
const SAMPLED_CODEC_IDS: [&str; 3] = ["A_FLAC", "A_TTA1", "A_WAVPACK4"];

/// The CodecIDs of the pictures whose frames a Matroska file holds as its
/// CodecPrivate says: each NAL unit behind its length
const CONFIGURED_CODEC_IDS: [&str; 2] = ["V_MPEG4/ISO/AVC", "V_MPEGH/ISO/HEVC"];

fn codec_id(entry: &TrackEntry) -> String {
    let data = entry.child(id::CODEC_ID).unwrap_or_default();

    String::from_utf8_lossy(data)
        .trim_end_matches('\0')
        .to_owned()
}

/// The frame rate that the first sequence header in `bytes` names, as frames
/// over seconds. A sequence extension after the header scales the rate by
/// frame_rate_extension_n + 1 over frame_rate_extension_d + 1 (ISO/IEC
/// 13818-2, 6.3.5). `None` where `bytes` hold no header, or a header with a
/// reserved frame_rate_code
fn sequence_frame_rate(bytes: &[u8]) -> Option<(u64, u64)> {
    let at = bytes.windows(4).position(|code| code == SEQUENCE_HEADER)?;
    let header = &bytes[at + 4..];
    // twelve bits of width, twelve of height, four of the aspect ratio
    let code = usize::from(header.get(3)? & 0x0F);
    let (frames, seconds) = *FRAME_RATES.get(code.checked_sub(1)?)?;

    let mut rest = header;
    while let Some(at) = rest.windows(4).position(|code| code == EXTENSION) {
        let extension = &rest[at + 4..];
        if extension.first().map(|byte| byte >> 4) == Some(SEQUENCE_EXTENSION_ID) {
            // low_delay, two bits of frame_rate_extension_n and five of
            // frame_rate_extension_d
            let Some(byte) = extension.get(5) else {
                break;
            };
            let n = u64::from((byte >> 5) & 0x03);
            let d = u64::from(byte & 0x1F);
            return Some((frames * (n + 1), seconds * (d + 1)));
        }
        rest = extension;
    }

    Some((frames, seconds))
}

/// Sets the DefaultDuration of `entry`, a picture of MPEG-1 or MPEG-2, to a
/// frame of the rate its CodecPrivate's sequence header names. The frame is
/// cut to the nanosecond, as mkvmerge writes it. ffmpeg writes a frame of
/// the rate it guesses. It writes 40 ms for any bare stream. It wrote 29.9
/// to 32.3 ms for films at 29.97 frames a second with 3:2 pulldown flags.
/// An entry without such a header keeps the DefaultDuration it has
fn restate_the_mpeg_video_default_duration(entry: &mut TrackEntry) {
    if !MPEG_VIDEO_CODEC_IDS.contains(&codec_id(entry).as_str()) {
        return;
    }

    if let Some((frames, seconds)) = entry.codec_private().and_then(sequence_frame_rate) {
        let nanos = NANOS_PER_SECOND * seconds / frames;
        entry.set_default_duration(Some(Duration::from_nanos(nanos)));
    }
}

/// Removes the CodecPrivate of `entry`, an entry of MPEG audio. ffmpeg
/// writes the bytes that an AVI file's format block has after its
/// WAVEFORMATEX. mkvmerge writes none
fn leave_out_the_codec_private_of_mpeg_audio(entry: &mut TrackEntry) {
    if MPEG_AUDIO_CODEC_IDS.contains(&codec_id(entry).as_str()) {
        entry.set_codec_private(None);
    }
}

/// Removes a DisplayUnit that says the display size is not known from
/// `entry`, where the entry states no display size. ffmpeg writes one for a
/// picture whose pixels' shape the file does not state. mkvmerge writes no
/// display size for it. A reader then takes the display size to be the
/// picture's (RFC 9559, 5.1.4.1.28.10)
fn leave_out_an_unknown_display_unit(entry: &mut TrackEntry) -> Result<(), muxkit::Error> {
    let Some(video) = entry.child(id::VIDEO) else {
        return Ok(());
    };

    let fields = children(video)?;
    let value = |id: id::Id| {
        let field = fields.iter().find(|field| field.header.id == id);
        field.and_then(|field| read_uint(field.data).ok())
    };
    let sized = value(id::DISPLAY_WIDTH).is_some() || value(id::DISPLAY_HEIGHT).is_some();
    if value(id::DISPLAY_UNIT) != Some(UNKNOWN_DISPLAY_UNIT) || sized {
        return Ok(());
    }

    let mut master = Vec::with_capacity(video.len());
    for field in fields
        .iter()
        .filter(|field| field.header.id != id::DISPLAY_UNIT)
    {
        master.extend_from_slice(field.bytes);
    }
    entry.set_child(id::VIDEO, Some(&master));

    Ok(())
}

/// `packet`, of a track whose DefaultDuration the output states in place of
/// ffmpeg's, as the output takes it. A block of ffmpeg's that states no
/// duration lasted ffmpeg's DefaultDuration. Such a packet lasts the
/// output's. A duration that a block states is written where it is not
/// what the output's DefaultDuration says
pub(super) fn last_by_the_restated_default(packet: &mut Packet<'_>) {
    if !packet.keep_duration {
        packet.duration = None;
    }

    packet.keep_duration = false;
}

/// `written`, an entry of ffmpeg's stream, as the output takes it.
///
/// It states no flag. The plan sets each flag the output has.
///
/// Its language is in both of its forms. ffmpeg writes the code of ISO
/// 639-2 alone. Where ffmpeg lists the codes of a transport stream's
/// descriptor, `eng,fre`, the first is the track's language. A code that
/// names no language is `und`, as mkvmerge writes it.
///
/// Its display size is in pixels, as mkvmerge writes it. ffmpeg writes an
/// anamorphic picture's display size as a ratio.
///
/// It states a bit depth for PCM, FLAC, TTA and WavPack, as mkvmerge writes
/// it. ffmpeg writes the width of its decoder's samples for any other
/// audio: 32 for AC-3.
///
/// Its Dolby Vision record is as mkvmerge writes one
/// (`record_as_mkvmerge_writes_it`).
///
/// The DefaultDuration of an MPEG-1 or MPEG-2 picture, a display size that
/// is not known and the CodecPrivate of MPEG audio are as mkvmerge writes
/// them.
///
/// The CodecPrivate of VC-1 is as mkvmerge writes it
/// (`restate_the_vc1_codec_private`).
///
/// Fails for a track of H.264 or HEVC without a CodecPrivate. ffmpeg makes
/// one of a transport stream's frames with its `extract_extradata` filter.
/// A build without that filter writes the frames as the stream has them,
/// behind start codes, which no reader of the output takes
pub(super) fn as_the_output_takes_it(written: &TrackEntry) -> Result<TrackEntry, muxkit::Error> {
    let mut data = Vec::with_capacity(written.data().len());
    for child in children(written.data())? {
        if child.header.id != id::BLOCK_ADDITION_MAPPING {
            data.extend_from_slice(child.bytes);
            continue;
        }

        let fields = children(child.data)?;
        let of_type = fields
            .iter()
            .find(|field| field.header.id == id::BLOCK_ADD_ID_TYPE);
        let id_type = of_type.and_then(|field| read_uint(field.data).ok());
        let mut mapping = Vec::with_capacity(child.data.len());
        for field in fields {
            let record = (field.header.id == id::BLOCK_ADD_ID_EXTRA_DATA)
                .then(|| record_as_mkvmerge_writes_it(id_type?, field.data))
                .flatten();
            match record {
                Some(record) => write_element(&mut mapping, field.header.id, &record),
                None => mapping.extend_from_slice(field.bytes),
            }
        }
        write_element(&mut data, id::BLOCK_ADDITION_MAPPING, &mapping);
    }

    let mut entry = TrackEntry::from_source(&data)?;
    for flag in FLAGS {
        entry.set_child(flag, None);
    }

    let text = |data: &[u8]| {
        let text = String::from_utf8_lossy(data);
        text.trim_end_matches('\0').to_owned()
    };
    if let Some(codes) = written.child(id::LANGUAGE).map(text) {
        let first = codes.split(',').next().unwrap_or_default();
        let undetermined = || (UNDETERMINED.to_owned(), UNDETERMINED.to_owned());
        let (iso_639_2, bcp47) =
            languages::matroska_forms_of_a_language(first).unwrap_or_else(undetermined);
        entry.set_language(&Language { iso_639_2, bcp47 });
    }

    let in_pixels = written.child(id::VIDEO).map(display_size_in_pixels);
    if let Some(video) = in_pixels.transpose()?.flatten() {
        entry.set_child(id::VIDEO, Some(&video));
    }
    leave_out_an_unknown_display_unit(&mut entry)?;
    restate_the_mpeg_video_default_duration(&mut entry);
    leave_out_the_codec_private_of_mpeg_audio(&mut entry);
    restate_the_vc1_codec_private(&mut entry);

    let codec_id = written.child(id::CODEC_ID).map(text).unwrap_or_default();
    let configured = written
        .codec_private()
        .is_some_and(|private| !private.is_empty());
    if CONFIGURED_CODEC_IDS.contains(&&codec_id[..]) && !configured {
        let reason = format!("ffmpeg gave its {codec_id} track no CodecPrivate");
        return Err(muxkit::Error::Format(reason));
    }

    let sampled = codec_id.starts_with("A_PCM/") || SAMPLED_CODEC_IDS.contains(&&codec_id[..]);
    if let Some(audio) = written.child(id::AUDIO).filter(|_| !sampled) {
        let mut master = Vec::with_capacity(audio.len());
        for child in children(audio)? {
            if child.header.id != id::BIT_DEPTH {
                master.extend_from_slice(child.bytes);
            }
        }
        entry.set_child(id::AUDIO, Some(&master));
    }

    Ok(entry)
}

/// `video`, the data of an entry's Video master, with its display size in
/// pixels, where the master gives it as a ratio. `None` where the master
/// gives it in pixels.
///
/// The display height is the picture's height, its crops taken off. The
/// display width is the width the ratio gives that height, to the nearest
/// pixel. mkvmerge writes 1047 by 576 for a picture of 720 by 576 at
/// 20:11. A DisplayUnit of pixels is the default (RFC 9559, 5.1.4.1.28.14)
fn display_size_in_pixels(video: &[u8]) -> Result<Option<Vec<u8>>, muxkit::Error> {
    let fields = children(video)?;
    let value = |id: id::Id| {
        let field = fields.iter().find(|field| field.header.id == id);
        field.and_then(|field| read_uint(field.data).ok())
    };
    if value(id::DISPLAY_UNIT) != Some(DISPLAY_ASPECT_RATIO) {
        return Ok(None);
    }

    let crops = value(id::PIXEL_CROP_TOP).unwrap_or(0) + value(id::PIXEL_CROP_BOTTOM).unwrap_or(0);
    let height = value(id::PIXEL_HEIGHT).and_then(|height| height.checked_sub(crops));
    let ratio = value(id::DISPLAY_WIDTH).zip(value(id::DISPLAY_HEIGHT));
    let (Some(height), Some((wide, high))) = (height, ratio.filter(|(_, high)| *high > 0)) else {
        return Ok(None);
    };
    let width = (2 * height * wide + high) / (2 * high);
    let mut master = Vec::with_capacity(video.len());
    for field in &fields {
        match field.header.id {
            id::DISPLAY_UNIT => {}
            id::DISPLAY_WIDTH => write_uint(&mut master, id::DISPLAY_WIDTH, width),
            id::DISPLAY_HEIGHT => write_uint(&mut master, id::DISPLAY_HEIGHT, height),
            _ => master.extend_from_slice(field.bytes),
        }
    }

    Ok(Some(master))
}
