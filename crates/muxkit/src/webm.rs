use crate::ebml::{
    Child, Header, Rebuilt, children, rebuild_to_end, uint_child, write_element, write_uint,
};
use crate::id::{self, Id};
use crate::{Error, TrackEntry};

/// The CodecIDs of the tracks a WebM file holds. The WebM guidelines name
/// VP8, VP9, Vorbis and Opus. AV1 is mkvmerge's, and its own WebM binding's
/// (`src/output/p_av1.cpp:148`)
const CODEC_IDS: [&[u8]; 5] = [b"V_VP8", b"V_VP9", b"V_AV1", b"A_VORBIS", b"A_OPUS"];

/// DisplayUnit values that give the picture a shape: centimetres, inches
/// and an aspect ratio. 0 is pixels and 4 is unknown (RFC 9559,
/// 5.1.4.1.28.14)
const SHAPED_UNITS: std::ops::RangeInclusive<u64> = 1..=3;

/// The children of an entry, at any depth, that a WebM file does not have.
/// The guidelines' table lists each as unsupported or as deprecated, but
/// for the last: MinCache, MaxCache, DefaultDecodedFieldDuration,
/// TrackTimestampScale, TrackOffset, AttachmentLink, CodecSettings,
/// CodecInfoURL, CodecDownloadURL, CodecDecodeAll, TrackOverlay,
/// TrackTranslate, TrackOperation, the five of DivX's trick tracks,
/// ColourSpace, GammaValue, FrameRate, ChannelPositions, the four of
/// ContentSignature, and CRC-32. The table lists BlockAdditionMapping as
/// supported, and mkvmerge leaves it out
/// (`src/merge/generic_packetizer.cpp:1374`): a reader of a WebM file
/// knows what the BlockMores of a BlockAddID hold by the ID alone.
///
/// An element the table does not know stays, as LanguageBCP47 and the
/// flags of RFC 9559 do in mkvmerge's files
const NOT_IN_AN_ENTRY: [Id; 28] = [
    0x6DE7,
    0x6DF8,
    0x234E7A,
    id::TRACK_TIMESTAMP_SCALE,
    0x537F,
    0x7446,
    0x3A9697,
    0x3B4040,
    0x26B240,
    0xAA,
    0x6FAB,
    0x6624,
    id::TRACK_OPERATION,
    0xC0,
    0xC1,
    0xC6,
    0xC7,
    0xC4,
    0x2EB524,
    0x2FB523,
    0x2383E3,
    0x7D7B,
    0x47E3,
    0x47E4,
    0x47E5,
    0x47E6,
    id::CRC_32,
    id::BLOCK_ADDITION_MAPPING,
];

/// The masters of an entry whose own children are looked at for what a
/// WebM file does not have
const ENTRY_MASTERS: [Id; 7] = [
    id::VIDEO,
    id::AUDIO,
    id::COLOUR,
    id::MASTERING_METADATA,
    id::CONTENT_ENCODINGS,
    id::CONTENT_ENCODING,
    id::CONTENT_ENCRYPTION,
];

/// What a WebM file keeps of a child of a master
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keeps {
    /// The child as it is
    Whole,
    /// The child, with what a WebM file keeps of its own children
    Trimmed,
}

/// What a WebM file keeps of `child` in the Chapters master `parent`: the
/// elements the WebM guidelines list as supported, which are those mkvmerge
/// keeps (`src/common/chapters/chapters.cpp:859-873`), and
/// ChapLanguageBCP47. The table does not know that one, and a name that
/// states its language in no other way would read as English without it.
/// `None` for a child that goes
fn of_chapters(parent: Id, child: Id) -> Option<Keeps> {
    match (parent, child) {
        (id::CHAPTERS, id::EDITION_ENTRY) => Some(Keeps::Trimmed),
        (id::EDITION_ENTRY | id::CHAPTER_ATOM, id::CHAPTER_ATOM) => Some(Keeps::Trimmed),
        (id::CHAPTER_ATOM, id::CHAPTER_DISPLAY) => Some(Keeps::Trimmed),
        (
            id::CHAPTER_ATOM,
            id::CHAPTER_UID
            | id::CHAPTER_STRING_UID
            | id::CHAPTER_TIME_START
            | id::CHAPTER_TIME_END,
        ) => Some(Keeps::Whole),
        (
            id::CHAPTER_DISPLAY,
            id::CHAP_STRING | id::CHAP_LANGUAGE | id::CHAP_LANGUAGE_BCP47 | id::CHAP_COUNTRY,
        ) => Some(Keeps::Whole),
        _ => None,
    }
}

/// What a WebM file keeps of `child` in the Tag master `parent`: the
/// elements the WebM guidelines list as supported, and TagLanguageBCP47,
/// which mkvmerge keeps with them (`src/common/tags/tags.cpp:298-316`).
/// A SimpleTag inside a SimpleTag goes. `None` for a child that goes
fn of_tags(parent: Id, child: Id) -> Option<Keeps> {
    match (parent, child) {
        (id::TAG, id::TARGETS | id::SIMPLE_TAG) => Some(Keeps::Trimmed),
        (id::TARGETS, id::TARGET_TYPE_VALUE | id::TARGET_TYPE | id::TAG_TRACK_UID) => {
            Some(Keeps::Whole)
        }
        (
            id::SIMPLE_TAG,
            id::TAG_NAME
            | id::TAG_LANGUAGE
            | id::TAG_LANGUAGE_BCP47
            | id::TAG_DEFAULT
            | id::TAG_STRING
            | id::TAG_BINARY,
        ) => Some(Keeps::Whole),
        _ => None,
    }
}

/// Writes into `out` what `keeps` keeps of the children of `parent`, whose
/// data is `data`. A CRC-32 goes with the rest: it counts the bytes its
/// master had, and WebM lists it as unsupported.
///
/// A SimpleTag's TagName comes first: "TagName SHOULD appear before the
/// tag data, i.e., TagString, TagBinary" (WebM guidelines, "Tagging")
fn trim(
    out: &mut Vec<u8>,
    parent: Id,
    data: &[u8],
    keeps: fn(Id, Id) -> Option<Keeps>,
) -> Result<(), Error> {
    let fields = children(data)?;
    let leads = |field: &&Child| parent == id::SIMPLE_TAG && field.header.id == id::TAG_NAME;
    let ordered = (fields.iter().filter(leads)).chain(fields.iter().filter(|f| !leads(f)));
    let mut inner = Vec::new();
    for child in ordered {
        match keeps(parent, child.header.id) {
            Some(Keeps::Whole) => out.extend_from_slice(child.bytes),
            Some(Keeps::Trimmed) => {
                inner.clear();
                trim(&mut inner, child.header.id, child.data, keeps)?;
                // a master without a child says nothing
                if !inner.is_empty() {
                    write_element(out, child.header.id, &inner);
                }
            }
            None => {}
        }
    }

    Ok(())
}

/// The data of a Chapters element that a WebM file holds, of the one whose
/// data is `data`. Empty where nothing is left. Fails for chapters that do
/// not read
pub(crate) fn chapters(data: &[u8]) -> Result<Vec<u8>, Error> {
    let mut kept = Vec::with_capacity(data.len());
    trim(&mut kept, id::CHAPTERS, data, of_chapters)?;

    Ok(kept)
}

/// The Tag elements a WebM file holds, of the Tag elements `data`.
///
/// A Tag that names an edition, a chapter or an attachment is left out,
/// whether it names a track too or not. WebM has no element that names
/// one, and without that target the Tag would describe more than it was
/// written of: the whole file, or the whole track. mkvmerge removes the
/// target and keeps the Tag. A Tag that keeps no SimpleTag is left out
/// too. Fails for a Tag that does not read
pub(crate) fn tags(data: &[u8]) -> Result<Vec<u8>, Error> {
    let mut kept = Vec::with_capacity(data.len());
    let mut tag = Vec::new();
    for element in children(data)? {
        if element.header.id != id::TAG {
            continue;
        }

        let fields = children(element.data)?;
        let mut names_another = false;
        for targets in fields.iter().filter(|f| f.header.id == id::TARGETS) {
            let unnamed = |id: Id| {
                matches!(
                    id,
                    id::TAG_EDITION_UID | id::TAG_CHAPTER_UID | id::TAG_ATTACHMENT_UID
                )
            };
            names_another |= children(targets.data)?.iter().any(|t| unnamed(t.header.id));
        }
        if names_another {
            continue;
        }

        tag.clear();
        trim(&mut tag, id::TAG, element.data, of_tags)?;
        let kept_fields = children(&tag)?;
        let has = |id: Id| kept_fields.iter().any(|f| f.header.id == id);
        if !has(id::SIMPLE_TAG) {
            continue;
        }

        // a Tag has a Targets (RFC 9559, 5.1.8.1.1), and one without a
        // child names the whole file
        let mut whole = Vec::with_capacity(tag.len() + 3);
        if !has(id::TARGETS) {
            write_element(&mut whole, id::TARGETS, &[]);
        }
        whole.extend_from_slice(&tag);
        write_element(&mut kept, id::TAG, &whole);
    }

    Ok(kept)
}

/// Fits `entry` to a WebM file. Fails for a codec a WebM file does not
/// hold, for a track whose frames are stored compressed, and for an entry
/// that does not read as far as it is looked at.
///
/// - WebM lists ContentCompression as unsupported, and a player that does
///   not know the element would decode the compressed bytes. So a
///   compressed track is refused, and its encoding is not left out. An
///   encoding is a compression where its ContentEncodingType is 0, which
///   it also is where it states none (RFC 9559, 5.1.4.1.31.4).
/// - What `NOT_IN_AN_ENTRY` lists goes.
/// - Its DisplayUnit goes where it is not pixels: "WebM files MUST only
///   support pixels for the DisplayUnit element" (WebM guidelines, "Muxer
///   Guidelines"). A picture with a shape keeps its height, and takes the
///   width that gives that shape. One of an unknown size takes the size
///   of its pixels
pub(crate) fn fit_entry(entry: &mut TrackEntry) -> Result<(), Error> {
    let codec_id = entry.child(id::CODEC_ID).unwrap_or_default();
    let codec_id = codec_id.strip_suffix(b"\0").unwrap_or(codec_id);
    if !CODEC_IDS.contains(&codec_id) {
        return Err(Error::Format(format!(
            "a WebM file holds no track of the codec {}",
            String::from_utf8_lossy(codec_id)
        )));
    }

    let encodings = entry.child(id::CONTENT_ENCODINGS).unwrap_or_default();
    for encoding in children(encodings)? {
        let fields = children(encoding.data)?;
        if uint_child(&fields, id::CONTENT_ENCODING_TYPE)?.unwrap_or(0) == 0 {
            return Err(Error::Format(
                "a WebM file holds no track whose frames are stored compressed".to_owned(),
            ));
        }
    }

    let mut kept = Vec::with_capacity(entry.data().len());
    without_what_webm_lacks(&mut kept, entry.data())?;
    if kept.len() != entry.data().len() {
        *entry = TrackEntry::from_source(&kept)?;
    }
    let in_pixels = match entry.child(id::VIDEO) {
        Some(video) => display_in_pixels(video)?,
        None => None,
    };
    if let Some(video) = in_pixels {
        entry.set_child(id::VIDEO, Some(&video));
    }

    Ok(())
}

/// Writes into `out` the children of the master of an entry whose data is
/// `data`, without those a WebM file does not have
fn without_what_webm_lacks(out: &mut Vec<u8>, data: &[u8]) -> Result<(), Error> {
    for child in children(data)? {
        let id = child.header.id;
        if NOT_IN_AN_ENTRY.contains(&id) {
            continue;
        }
        if ENTRY_MASTERS.contains(&id) {
            let mut inner = Vec::with_capacity(child.data.len());
            without_what_webm_lacks(&mut inner, child.data)?;
            write_element(out, id, &inner);
        } else {
            out.extend_from_slice(child.bytes);
        }
    }

    Ok(())
}

/// The data of the Video master `video` with its display size in pixels.
/// `None` where it is in pixels already
fn display_in_pixels(video: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    let fields = children(video)?;
    let uint = |id: Id| uint_child(&fields, id);
    let unit = uint(id::DISPLAY_UNIT)?.unwrap_or(0);
    if unit == 0 {
        return Ok(None);
    }

    let cropped = uint(id::PIXEL_CROP_TOP)?
        .unwrap_or(0)
        .saturating_add(uint(id::PIXEL_CROP_BOTTOM)?.unwrap_or(0));
    let height = uint(id::PIXEL_HEIGHT)?.map(|height| height.saturating_sub(cropped));
    let shape = uint(id::DISPLAY_WIDTH)?.zip(uint(id::DISPLAY_HEIGHT)?);
    let shape = shape.filter(|(_, high)| *high > 0 && SHAPED_UNITS.contains(&unit));
    // a width of 0 is no size: a side of 0, or no height left by the crop
    let size = shape.zip(height).and_then(|((wide, high), height)| {
        let (wide, high) = (u128::from(wide), u128::from(high));
        let width = (u128::from(height) * wide + high / 2) / high;
        let width = u64::try_from(width).ok().filter(|width| *width > 0)?;
        Some((width, height))
    });

    let mut data = Vec::with_capacity(video.len());
    let header = Header::new(id::VIDEO, 0);
    rebuild_to_end(&mut data, header, video, |out, rebuilt| {
        match rebuilt {
            Rebuilt::Child(field) => {
                let of_display = matches!(
                    field.header.id,
                    id::DISPLAY_UNIT | id::DISPLAY_WIDTH | id::DISPLAY_HEIGHT
                );
                if !of_display {
                    out.extend_from_slice(field.bytes);
                }
            }
            Rebuilt::End => {
                if let Some((width, height)) = size {
                    write_uint(out, id::DISPLAY_WIDTH, width);
                    write_uint(out, id::DISPLAY_HEIGHT, height);
                }
            }
        }
        Ok(())
    })?;

    Ok(Some(data))
}
