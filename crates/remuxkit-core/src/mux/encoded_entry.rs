use muxkit::ebml::{Child, children, read_uint, rebuild, uint_child, write_element, write_uint};
use muxkit::id::{self, Id};
use muxkit::{BlockAdditionMapping, EntryEdits, TrackEntry, TrackFlag};

use super::MuxError;
use crate::probe::Hdr10Info;
use crate::spec::Edit;

/// The CodecID of a FLAC track
const FLAC_CODEC_ID: &[u8] = b"A_FLAC";

/// The DisplayUnit of a display size that is an aspect ratio
const DISPLAY_ASPECT_RATIO: u64 = 3;

/// The fields of the fed track's entry that an encoded track takes. ffmpeg
/// writes a language and flags of its own, which say nothing of the track
const FROM_THE_FED_TRACK: [Id; 11] = [
    id::FLAG_ENABLED,
    id::FLAG_DEFAULT,
    id::FLAG_FORCED,
    id::FLAG_HEARING_IMPAIRED,
    id::FLAG_VISUAL_IMPAIRED,
    id::FLAG_TEXT_DESCRIPTIONS,
    id::FLAG_ORIGINAL,
    id::FLAG_COMMENTARY,
    id::NAME,
    id::LANGUAGE,
    id::LANGUAGE_BCP47,
];

/// The fields of ffmpeg's entry that an encoded track takes as ffmpeg
/// writes them. Its Video and its Audio master are written apart
const FROM_THE_ENCODE: [Id; 7] = [
    id::TRACK_TYPE,
    id::FLAG_LACING,
    id::CODEC_ID,
    id::CODEC_PRIVATE,
    id::CODEC_DELAY,
    id::SEEK_PRE_ROLL,
    id::DEFAULT_DURATION,
];

/// The fields of a Video master that state the picture's size in pixels
const PIXEL_SIZE: [Id; 2] = [id::PIXEL_WIDTH, id::PIXEL_HEIGHT];

/// The fields of a Video master that state the size the picture is shown
/// at
const DISPLAY_SIZE: [Id; 3] = [id::DISPLAY_WIDTH, id::DISPLAY_HEIGHT, id::DISPLAY_UNIT];

/// How far apart the aspects of two display sizes may be and still be
/// one, as a share of one. A display size in whole pixels rounds its
/// aspect
const SAME_ASPECT_SHARE: f64 = 0.01;

/// The fields of a Video master that crop the picture
const PIXEL_CROP: [Id; 4] = [
    id::PIXEL_CROP_BOTTOM,
    id::PIXEL_CROP_TOP,
    id::PIXEL_CROP_LEFT,
    id::PIXEL_CROP_RIGHT,
];

/// What the output says of a track that an encode writes, beside the entry
/// ffmpeg writes of it
#[derive(Debug, Clone, Copy)]
pub(super) struct EncodedTrackPlan<'a> {
    /// Its TrackNumber in the output
    pub(super) number: u64,
    pub(super) uid: u64,
    /// Whether the output keeps it beside the fed track. Such a track is no
    /// default track and has no name, unless its edits give it either
    pub(super) derived: bool,
    pub(super) edits: &'a EntryEdits,
    /// The mappings of the metadata a carry writes into the encoded frames
    pub(super) mappings: &'a [BlockAdditionMapping],
    /// The aspect the plan shows the encoded picture at, a width over a
    /// height (`Encoding::shown_aspect`)
    pub(super) shown_aspect: Option<(u64, u64)>,
}

/// The entry of a track that an encode writes, as the output holds it.
/// `fed` is the entry of the fed track. `encoded` is the entry ffmpeg wrote
/// of the encoded track.
///
/// The entry starts with the plan's number and UID. Then come the fed
/// track's flags, name and languages, since ffmpeg's say nothing of the
/// track. FlagEnabled is the fed track's too, as the track's plain remux
/// keeps it. The plan's edits follow, then ffmpeg's codec fields, then the
/// plan's mappings. A FLAC track keeps ffmpeg's CodecPrivate. Its
/// STREAMINFO states no totals until the mux writes them at the track's end
pub(super) fn encoded_entry(
    fed: &TrackEntry,
    encoded: &TrackEntry,
    plan: EncodedTrackPlan<'_>,
) -> Result<TrackEntry, MuxError> {
    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, plan.number);
    write_uint(&mut data, id::TRACK_UID, plan.uid);
    for field in children(fed.data())? {
        let left_out_of_derived = matches!(field.header.id, id::FLAG_DEFAULT | id::NAME);
        if FROM_THE_FED_TRACK.contains(&field.header.id) && !(plan.derived && left_out_of_derived) {
            data.extend_from_slice(field.bytes);
        }
    }

    // an entry without FlagDefault has it on
    if plan.derived && !plan.edits.flags.contains_key(&TrackFlag::Default) {
        write_uint(&mut data, id::FLAG_DEFAULT, 0);
    }

    // each edit takes the place of the field it sets, after the fields
    // that stay
    let mut described = TrackEntry::from_source(&data)?;
    for (flag, set) in &plan.edits.flags {
        described.set_flag(*flag, *set);
    }
    match &plan.edits.name {
        Edit::Keep => {}
        Edit::Set(name) => described.set_name(Some(name)),
        Edit::Clear => described.set_name(None),
    }
    if let Some(language) = &plan.edits.language {
        described.set_language(language);
    }

    let mut data = described.data().to_vec();
    let fields = children(encoded.data())?;
    let codec_id = fields.iter().find(|field| field.header.id == id::CODEC_ID);
    let is_flac = codec_id.is_some_and(|codec_id| codec_id.data == FLAC_CODEC_ID);
    for field in &fields {
        match field.header.id {
            id::VIDEO => {
                let fed = fed.child(id::VIDEO);
                write_encoded_video(&mut data, field.data, fed, plan.shown_aspect)?;
            }
            // ffmpeg writes a BitDepth of 32 for a lossy codec. A lossy
            // codec's samples have no bit depth
            id::AUDIO if !is_flac => {
                rebuild(&mut data, field.header, field.data, |out, child| {
                    if child.header.id != id::BIT_DEPTH {
                        out.extend_from_slice(child.bytes);
                    }
                    Ok(())
                })?;
            }
            id::AUDIO => data.extend_from_slice(field.bytes),
            taken if FROM_THE_ENCODE.contains(&taken) => data.extend_from_slice(field.bytes),
            _ => {}
        }
    }

    let mut entry = TrackEntry::from_source(&data)?;
    for mapping in plan.mappings {
        entry.add_mapping(mapping);
    }

    Ok(entry)
}

/// The bytes the entry of an encoded track takes besides ffmpeg's fields.
/// They are the fields `encoded_entry` takes of `fed`, the fed track's
/// entry, with its Video master. They are also the plan's `edits` and the
/// carry's `mappings`. Each counts whole, though an edit may take the
/// place of a fed field
pub(super) fn bytes_beside_the_encode(
    fed: &TrackEntry,
    edits: &EntryEdits,
    mappings: &[BlockAdditionMapping],
) -> Result<u64, MuxError> {
    let taken = |field: &&Child| {
        let id = field.header.id;
        FROM_THE_FED_TRACK.contains(&id) || id == id::VIDEO
    };
    let of_fed: usize = (children(fed.data())?.iter())
        .filter(taken)
        .map(|field| field.bytes.len())
        .sum();

    let mut edited = TrackEntry::from_source(&[])?;
    for (flag, set) in &edits.flags {
        edited.set_flag(*flag, *set);
    }
    if let Edit::Set(name) = &edits.name {
        edited.set_name(Some(name));
    }
    if let Some(language) = &edits.language {
        edited.set_language(language);
    }
    for mapping in mappings {
        edited.add_mapping(mapping);
    }

    Ok((of_fed + edited.data().len()) as u64)
}

/// Writes the Video master of an encoded track. `encoded` is the data of
/// the master ffmpeg wrote. `fed` is the data of the fed track's master.
/// `shown_aspect` is the aspect the plan shows the picture at, a width
/// over a height.
///
/// The pixel size is ffmpeg's. The fed track's PixelCrop fields are left
/// out, since ffmpeg took that crop off the picture it encoded. The display
/// size is the fed track's where ffmpeg's pixel size is the fed track's and
/// the fed track crops nothing. The fed track's display size must also
/// show the picture at `shown_aspect`, where the plan gives one. Otherwise
/// the display size is `shown_aspect`, as an aspect ratio. A `shown_aspect`
/// that is the shape of ffmpeg's pixel size needs no display size, and
/// none is written. Without a `shown_aspect` the display size is ffmpeg's.
/// Every other field is the fed track's, so the output keeps the fed
/// track's colour fields
fn write_encoded_video(
    out: &mut Vec<u8>,
    encoded: &[u8],
    fed: Option<&[u8]>,
    shown_aspect: Option<(u64, u64)>,
) -> Result<(), MuxError> {
    let encoded = children(encoded)?;
    let fed = fed.map(children).transpose()?.unwrap_or_default();
    let pixel_size = |fields: &[Child]| {
        let width = uint_child(fields, id::PIXEL_WIDTH)?;
        let height = uint_child(fields, id::PIXEL_HEIGHT)?;
        Ok::<_, MuxError>((width, height))
    };
    let mut cropped = false;
    for field in fed.iter().filter(|f| PIXEL_CROP.contains(&f.header.id)) {
        cropped |= read_uint(field.data)? > 0;
    }
    let encoded_size = pixel_size(&encoded)?;
    let kept_size = !cropped && encoded_size == pixel_size(&fed)?;
    let fed_shows = |(width, height): (u64, u64)| {
        let wanted = width as f64 / height.max(1) as f64;
        let fed = aspect_of(&fed)?;

        Ok::<_, MuxError>(fed.is_some_and(|fed| (fed / wanted - 1.0).abs() <= SAME_ASPECT_SHARE))
    };
    let fed_display = match shown_aspect {
        Some(aspect) => kept_size && fed_shows(aspect)?,
        None => kept_size,
    };
    let shape_of_the_pixels = |(width, height): (u64, u64)| match encoded_size {
        (Some(pixel_width), Some(pixel_height)) => {
            u128::from(width) * u128::from(pixel_height)
                == u128::from(height) * u128::from(pixel_width)
        }
        _ => false,
    };

    let mut data = Vec::new();
    let mut copy_fields = |fields: &[Child], ids: &[Id]| {
        for field in fields.iter().filter(|f| ids.contains(&f.header.id)) {
            data.extend_from_slice(field.bytes);
        }
    };
    copy_fields(&encoded, &PIXEL_SIZE);
    match (fed_display, shown_aspect) {
        (true, _) => copy_fields(&fed, &DISPLAY_SIZE),
        (false, Some(aspect)) if shape_of_the_pixels(aspect) => {}
        (false, Some((width, height))) => {
            write_uint(&mut data, id::DISPLAY_WIDTH, width);
            write_uint(&mut data, id::DISPLAY_HEIGHT, height);
            write_uint(&mut data, id::DISPLAY_UNIT, DISPLAY_ASPECT_RATIO);
        }
        (false, None) => copy_fields(&encoded, &DISPLAY_SIZE),
    }
    for field in &fed {
        let field_id = field.header.id;
        let replaced = PIXEL_SIZE.contains(&field_id) || DISPLAY_SIZE.contains(&field_id);
        // a CRC-32 of the fed track's master is not true of the new one
        if !replaced && !PIXEL_CROP.contains(&field_id) && field_id != id::CRC_32 {
            data.extend_from_slice(field.bytes);
        }
    }

    write_element(out, id::VIDEO, &data);

    Ok(())
}

/// `entry` with the static HDR10 values `values` in the fields of its
/// Colour master that state them: MaxCLL, MaxFALL, and the LuminanceMax and
/// LuminanceMin of its MasteringMetadata. A field that `values` leaves out
/// goes. A field the entry does not state stays out, and so does a master
/// that is not there. A luminance is a float of 4 bytes, as Matroska stores
/// it
pub(super) fn with_static_hdr10(
    entry: &TrackEntry,
    values: Hdr10Info,
) -> Result<TrackEntry, MuxError> {
    let mut data = Vec::new();
    for field in children(entry.data())? {
        if field.header.id != id::VIDEO {
            data.extend_from_slice(field.bytes);
            continue;
        }

        rebuild(&mut data, field.header, field.data, |out, video| {
            if video.header.id != id::COLOUR {
                out.extend_from_slice(video.bytes);
                return Ok(());
            }

            rebuild(out, video.header, video.data, |out, colour| {
                match colour.header.id {
                    id::MAX_CLL => write_light(out, id::MAX_CLL, values.max_cll),
                    id::MAX_FALL => write_light(out, id::MAX_FALL, values.max_fall),
                    id::MASTERING_METADATA => {
                        rebuild(out, colour.header, colour.data, |out, mastering| {
                            match mastering.header.id {
                                id::LUMINANCE_MAX => {
                                    write_luminance(out, id::LUMINANCE_MAX, values.max_luminance);
                                }
                                id::LUMINANCE_MIN => {
                                    write_luminance(out, id::LUMINANCE_MIN, values.min_luminance);
                                }
                                _ => out.extend_from_slice(mastering.bytes),
                            }
                            Ok(())
                        })?;
                    }
                    _ => out.extend_from_slice(colour.bytes),
                }
                Ok(())
            })
        })?;
    }

    Ok(TrackEntry::from_source(&data)?)
}

/// Writes the light level `id` of `nits`, where it is known
fn write_light(out: &mut Vec<u8>, id: Id, nits: Option<u32>) {
    if let Some(nits) = nits {
        write_uint(out, id, nits.into());
    }
}

/// Writes the luminance `id` of `nits` as a float of 4 bytes, where it is
/// known
fn write_luminance(out: &mut Vec<u8>, id: Id, nits: Option<f64>) {
    if let Some(nits) = nits {
        write_element(out, id, &(nits as f32).to_be_bytes());
    }
}

/// The aspect the fields of a Video master show the picture at: the
/// display size's where it states one, else the pixel size's. `None`
/// without a height
fn aspect_of(fields: &[Child]) -> Result<Option<f64>, MuxError> {
    let width = uint_child(fields, id::DISPLAY_WIDTH)?.or(uint_child(fields, id::PIXEL_WIDTH)?);
    let height = uint_child(fields, id::DISPLAY_HEIGHT)?.or(uint_child(fields, id::PIXEL_HEIGHT)?);
    let size = width.zip(height).filter(|(_, height)| *height > 0);

    Ok(size.map(|(width, height)| width as f64 / height as f64))
}
