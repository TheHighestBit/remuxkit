use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::Path;

use super::Error;
use super::chapters::{self, ChapterShape};
use super::ebml::{
    Child, find_child, float_child, read_child_header, readable_children, uint_child,
};
use super::id::{self, Id};
use super::identity::{
    AdditionMapping, AttachedFile, Colour, ContentCompression, ContentEncoding, Identity,
    MasteringMetadata, TrackEntry, TrackFlags, Video,
};
use super::layout::{Layout, Placed, passed_over, read_placed};
use super::read::{read_data, seek_to, skip};

/// The largest field a read takes. A larger field is stepped over, as are a
/// CodecPrivate and a FileData
const MOST_FIELD_BYTES: u64 = 1 << 20;

/// The largest Chapters a read takes. A reader of the file's clusters
/// holds none larger
const MOST_CHAPTERS_BYTES: u64 = 64 << 20;

/// What the Matroska file `path` says of itself. Fails when the file is
/// not Matroska or cannot be read. A field that cannot be read is left out,
/// and so are the fields of its master after it
pub fn identify(path: &Path) -> Result<Identity, Error> {
    identify_from(&mut BufReader::new(File::open(path)?))
}

pub(super) fn identify_from<R: Read + Seek>(input: &mut BufReader<R>) -> Result<Identity, Error> {
    let layout = Layout::read(input)?;
    let mut identity = Identity::default();

    if let Some(info) = layout.first(id::INFO) {
        let read = read_fields(input, info, &[])?;
        let fields = readable_children(&read.kept);
        identity.title = text_child(&fields, id::TITLE);
        identity.writing_app = text_child(&fields, id::WRITING_APP);
    }

    for tracks in tracks_elements(&layout) {
        identity.tracks.extend(read_track_entries(input, tracks)?);
    }

    let mut place = 0;
    for attachments in layout.all_as_found(id::ATTACHMENTS) {
        let files = read_attached_files(input, attachments, &mut place)?;
        identity.attachments.extend(files);
    }

    if let Some(chapters) = layout.listed_or_first(id::CHAPTERS) {
        identity.chapters = read_chapter_shape(input, chapters)?;
    }

    Ok(identity)
}

/// The Tracks elements that hold the file's entries. Every one ahead of
/// the first Cluster does. A file with none there has its first one after
/// the Cluster
pub(super) fn tracks_elements(layout: &Layout) -> Vec<Placed> {
    let ahead_of_clusters = |tracks: &Placed| layout.first_cluster.is_none_or(|at| tracks.at < at);
    let ahead: Vec<Placed> = layout.all(id::TRACKS).filter(ahead_of_clusters).collect();

    match ahead.is_empty() {
        true => layout.first(id::TRACKS).into_iter().collect(),
        false => ahead,
    }
}

/// The fields of a master that a read takes whole, and the headers of those
/// it steps over
#[derive(Debug, Default)]
pub(super) struct Fields {
    /// As the master's data holds them
    pub(super) kept: Vec<u8>,
    /// Each field the read stepped over, with where it starts in the file
    pub(super) stepped_over: Vec<Placed>,
}

/// The fields of `master`. A field `step_over` names is stepped over. So is
/// one larger than `MOST_FIELD_BYTES`. The read ends at the first field
/// that cannot be read
pub(super) fn read_fields<R: Read + Seek>(
    input: &mut BufReader<R>,
    master: Placed,
    step_over: &[Id],
) -> Result<Fields, Error> {
    let mut fields = Fields::default();
    let Some(mut left) = master.header.size else {
        return Ok(fields);
    };

    let mut at = master.data_at();
    seek_to(input, at)?;
    while left > 0 {
        let Some(header) = passed_over(read_child_header(input, &mut left).map(Some))? else {
            break;
        };
        let field = Placed { at, header };
        at += field.len();
        let size = header.size.unwrap_or(0);
        if step_over.contains(&header.id) || size > MOST_FIELD_BYTES {
            fields.stepped_over.push(field);
            skip(input, header)?;
            continue;
        }

        let Some(data) = passed_over(read_data(input, header).map(Some))? else {
            break;
        };
        header.write(&mut fields.kept);
        fields.kept.extend(data);
    }

    Ok(fields)
}

/// The fields of each child `kind` of `master`, read as `read_fields` reads
/// them, with where the child starts. The children are read in one pass, up
/// to the first that cannot be read
pub(super) fn read_fields_of_each<R: Read + Seek>(
    input: &mut BufReader<R>,
    master: Placed,
    kind: Id,
    step_over: &[Id],
) -> Result<Vec<(Placed, Fields)>, Error> {
    let mut read = Vec::new();
    let Some(mut left) = master.header.size else {
        return Ok(read);
    };

    let mut at = master.data_at();
    while left > 0 {
        seek_to(input, at)?;
        let Some(header) = passed_over(read_child_header(input, &mut left).map(Some))? else {
            break;
        };
        let child = Placed { at, header };
        if header.id == kind {
            read.push((child, read_fields(input, child, step_over)?));
        }

        at += child.len();
    }

    Ok(read)
}

/// The entries of `tracks`, each read without its CodecPrivate
fn read_track_entries<R: Read + Seek>(
    input: &mut BufReader<R>,
    tracks: Placed,
) -> Result<Vec<TrackEntry>, Error> {
    let entries = read_fields_of_each(input, tracks, id::TRACK_ENTRY, &[id::CODEC_PRIVATE])?;

    Ok((entries.iter())
        .map(|(_, read)| track_entry(&read.kept))
        .collect())
}

/// The AttachedFiles of `attachments`, each read without its data. `place`
/// is the place of the last AttachedFile read before them
fn read_attached_files<R: Read + Seek>(
    input: &mut BufReader<R>,
    attachments: Placed,
    place: &mut u64,
) -> Result<Vec<AttachedFile>, Error> {
    let mut files = Vec::new();
    let read = read_fields_of_each(input, attachments, id::ATTACHED_FILE, &[id::FILE_DATA])?;
    for (_, read) in read {
        *place += 1;
        let fields = readable_children(&read.kept);
        let data = (read.stepped_over.iter().map(|field| field.header))
            .find(|header| header.id == id::FILE_DATA);
        files.push(AttachedFile {
            place: *place,
            uid: uint_child(&fields, id::FILE_UID).ok().flatten(),
            name: text_child(&fields, id::FILE_NAME),
            media_type: text_child(&fields, id::FILE_MEDIA_TYPE),
            description: text_child(&fields, id::FILE_DESCRIPTION),
            size: data.and_then(|header| header.size),
        });
    }

    Ok(files)
}

/// The shape of the chapters `chapters` holds, of its children that read.
/// `None` when they hold no chapter, when none of them reads, and for an
/// element larger than `MOST_CHAPTERS_BYTES`
fn read_chapter_shape<R: Read + Seek>(
    input: &mut BufReader<R>,
    chapters: Placed,
) -> Result<Option<ChapterShape>, Error> {
    let Some(data) = passed_over(read_placed(input, chapters, MOST_CHAPTERS_BYTES))? else {
        return Ok(None);
    };
    let read = readable_children(&data);
    let end = read.last().map_or(0, |last| last.at + last.bytes.len());
    let shape = chapters::shape(&data[..end]);

    Ok(Some(shape).filter(|shape| *shape != ChapterShape::Plain(Vec::new())))
}

/// The TrackEntry whose data is `data`
fn track_entry(data: &[u8]) -> TrackEntry {
    let fields = readable_children(data);
    let uint = |id| uint_child(&fields, id).ok().flatten();
    let flag = |id| uint(id).map(|value| value != 0);
    let content_encodings = find_child(&fields, id::CONTENT_ENCODINGS)
        .map(|encodings| {
            let encodings = readable_children(encodings.data);
            let encodings = encodings
                .iter()
                .filter(|e| e.header.id == id::CONTENT_ENCODING);
            encodings
                .map(|encoding| content_encoding(encoding.data))
                .collect()
        })
        .unwrap_or_default();
    let mappings = fields
        .iter()
        .filter(|f| f.header.id == id::BLOCK_ADDITION_MAPPING);

    TrackEntry {
        number: uint(id::TRACK_NUMBER),
        uid: uint(id::TRACK_UID),
        track_type: uint(id::TRACK_TYPE),
        codec_id: text_child(&fields, id::CODEC_ID),
        name: text_child(&fields, id::NAME),
        language: text_child(&fields, id::LANGUAGE),
        language_bcp47: text_child(&fields, id::LANGUAGE_BCP47),
        flags: TrackFlags {
            enabled: flag(id::FLAG_ENABLED),
            default: flag(id::FLAG_DEFAULT),
            forced: flag(id::FLAG_FORCED),
            hearing_impaired: flag(id::FLAG_HEARING_IMPAIRED),
            visual_impaired: flag(id::FLAG_VISUAL_IMPAIRED),
            text_descriptions: flag(id::FLAG_TEXT_DESCRIPTIONS),
            original: flag(id::FLAG_ORIGINAL),
            commentary: flag(id::FLAG_COMMENTARY),
        },
        default_duration: uint(id::DEFAULT_DURATION),
        content_encodings,
        video: find_child(&fields, id::VIDEO).map(|v| video(v.data)),
        block_addition_mappings: mappings.map(|m| addition_mapping(m.data)).collect(),
        max_block_addition_id: uint(id::MAX_BLOCK_ADDITION_ID),
    }
}

/// The ContentEncoding whose data is `data`, with the defaults of the
/// fields it leaves out
fn content_encoding(data: &[u8]) -> ContentEncoding {
    let fields = readable_children(data);
    let uint = |id| uint_child(&fields, id).ok().flatten();
    let compression = find_child(&fields, id::CONTENT_COMPRESSION).map(|compression| {
        let fields = readable_children(compression.data);
        ContentCompression {
            algorithm: uint_child(&fields, id::CONTENT_COMP_ALGO)
                .ok()
                .flatten()
                .unwrap_or(0),
            settings: find_child(&fields, id::CONTENT_COMP_SETTINGS).map(|f| f.data.to_vec()),
        }
    });

    ContentEncoding {
        order: uint(id::CONTENT_ENCODING_ORDER).unwrap_or(0),
        scope: uint(id::CONTENT_ENCODING_SCOPE).unwrap_or(1),
        kind: uint(id::CONTENT_ENCODING_TYPE).unwrap_or(0),
        compression,
    }
}

/// The BlockAdditionMapping whose data is `data`
fn addition_mapping(data: &[u8]) -> AdditionMapping {
    let fields = readable_children(data);
    let uint = |id| uint_child(&fields, id).ok().flatten();

    AdditionMapping {
        value: uint(id::BLOCK_ADD_ID_VALUE),
        name: text_child(&fields, id::BLOCK_ADD_ID_NAME),
        id_type: uint(id::BLOCK_ADD_ID_TYPE),
        extra_data: find_child(&fields, id::BLOCK_ADD_ID_EXTRA_DATA).map(|f| f.data.to_vec()),
    }
}

/// The Video master whose data is `data`
fn video(data: &[u8]) -> Video {
    let fields = readable_children(data);
    let uint = |id| uint_child(&fields, id).ok().flatten();

    Video {
        pixel_width: uint(id::PIXEL_WIDTH),
        pixel_height: uint(id::PIXEL_HEIGHT),
        display_width: uint(id::DISPLAY_WIDTH),
        display_height: uint(id::DISPLAY_HEIGHT),
        display_unit: uint(id::DISPLAY_UNIT),
        colour: find_child(&fields, id::COLOUR).map(|c| colour(c.data)),
    }
}

/// The Colour master whose data is `data`
fn colour(data: &[u8]) -> Colour {
    let fields = readable_children(data);
    let uint = |id| uint_child(&fields, id).ok().flatten();

    Colour {
        matrix_coefficients: uint(id::MATRIX_COEFFICIENTS),
        bits_per_channel: uint(id::BITS_PER_CHANNEL),
        chroma_subsampling_horz: uint(id::CHROMA_SUBSAMPLING_HORZ),
        chroma_subsampling_vert: uint(id::CHROMA_SUBSAMPLING_VERT),
        cb_subsampling_horz: uint(id::CB_SUBSAMPLING_HORZ),
        cb_subsampling_vert: uint(id::CB_SUBSAMPLING_VERT),
        chroma_siting_horz: uint(id::CHROMA_SITING_HORZ),
        chroma_siting_vert: uint(id::CHROMA_SITING_VERT),
        range: uint(id::RANGE),
        transfer_characteristics: uint(id::TRANSFER_CHARACTERISTICS),
        primaries: uint(id::PRIMARIES),
        max_cll: uint(id::MAX_CLL),
        max_fall: uint(id::MAX_FALL),
        mastering: find_child(&fields, id::MASTERING_METADATA).map(|m| mastering(m.data)),
    }
}

/// The MasteringMetadata master whose data is `data`
fn mastering(data: &[u8]) -> MasteringMetadata {
    let fields = readable_children(data);
    let float = |id| float_child(&fields, id).ok().flatten();

    MasteringMetadata {
        primary_r_x: float(id::PRIMARY_R_CHROMATICITY_X),
        primary_r_y: float(id::PRIMARY_R_CHROMATICITY_Y),
        primary_g_x: float(id::PRIMARY_G_CHROMATICITY_X),
        primary_g_y: float(id::PRIMARY_G_CHROMATICITY_Y),
        primary_b_x: float(id::PRIMARY_B_CHROMATICITY_X),
        primary_b_y: float(id::PRIMARY_B_CHROMATICITY_Y),
        white_point_x: float(id::WHITE_POINT_CHROMATICITY_X),
        white_point_y: float(id::WHITE_POINT_CHROMATICITY_Y),
        luminance_max: float(id::LUMINANCE_MAX),
        luminance_min: float(id::LUMINANCE_MIN),
    }
}

/// The text of the first of `fields` that is `id`. A zero byte pads a
/// string, and ends its text
fn text_child(fields: &[Child], id: Id) -> Option<String> {
    let data = find_child(fields, id)?.data;
    let end = data.iter().position(|b| *b == 0).unwrap_or(data.len());

    Some(String::from_utf8_lossy(&data[..end]).into_owned())
}
