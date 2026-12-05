use super::Mp4Error;
use super::boxes::{BoxPath, ChildBox, Fields, FourCc, checked_children, children};

/// The fixed fields of a `tx3g` entry ahead of its boxes: its display
/// flags, justification, background colour, text box and style record
const TIMED_TEXT_FIELDS: usize = 30;

/// One entry of a track's `stsd`
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SampleEntry {
    pub(crate) fourcc: FourCc,
    pub(crate) data_reference_index: u16,
    pub(crate) fields: EntryFields,
    /// The entry's boxes, whole and in file order. Each fits in the entry.
    /// They stay one buffer, so a forged entry of many small boxes costs
    /// no more than its bytes
    boxes: Vec<u8>,
    /// The entry's bytes after its box header, as the file holds them
    body: Vec<u8>,
}

impl SampleEntry {
    /// The entry's boxes, in file order. An entry whose layout the reader
    /// does not know has none: its bytes are all in `EntryFields::Other`
    pub(crate) fn children(&self) -> impl Iterator<Item = ChildBox<'_>> {
        checked_children(&self.boxes)
    }

    /// The body of the entry's first box of `kind`
    pub(crate) fn child(&self, kind: &[u8; 4]) -> Option<&[u8]> {
        (self.children())
            .find(|child| child.kind.0 == *kind)
            .map(|child| child.body)
    }

    /// The entry as a box: its size in 32 bits, its type and its body
    pub(crate) fn whole_box(&self) -> Vec<u8> {
        let size = (8 + self.body.len()) as u32;

        [&size.to_be_bytes()[..], &self.fourcc.0, &self.body].concat()
    }
}

/// What a track's `stsd` holds. Only the entry the track's samples use is
/// parsed
#[derive(Debug)]
pub(super) struct SampleDescriptions {
    /// The entry the runs of `stsc` all name, or the first where they do
    /// not name one entry of the `stsd`
    pub(super) in_use: SampleEntry,
    /// The number of `in_use`, from 1
    pub(super) number: u32,
    /// At least 1
    pub(super) count: u32,
    /// `in_use` is `encv` or `enca`. So is an entry, where the runs of
    /// `stsc` do not name one entry
    pub(super) encrypted: bool,
}

/// The fields of a sample entry ahead of its boxes, by the track's handler
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EntryFields {
    /// The entry of a `vide` track
    Visual(VisualFields),
    /// The entry of a `soun` track
    Sound(SoundFields),
    /// The bytes after the data reference index of any other entry, up to
    /// its boxes when the reader knows where they start
    Other(Vec<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VisualFields {
    pub(crate) width: u16,
    pub(crate) height: u16,
    /// Bits a pixel. 24 is colour without alpha
    pub(crate) depth: u16,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SoundFields {
    /// The QuickTime version of the entry: 0, 1 or 2
    pub(crate) version: u16,
    pub(crate) channels: u16,
    /// Bits a sample
    pub(crate) sample_size: u16,
    pub(crate) compression_id: i16,
    /// The field's 32 bits, unchanged. Most entries hold the rate in 16.16
    /// fixed point. ffmpeg writes a TrueHD entry's rate as a plain number.
    /// A QuickTime version 2 entry holds its rate in its extension
    pub(crate) sample_rate: u32,
    pub(crate) extension: SoundExtension,
}

/// The fields QuickTime adds to a sound entry of version 1 or 2
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum SoundExtension {
    Absent,
    QuickTimeV1 {
        samples_per_packet: u32,
        bytes_per_packet: u32,
        bytes_per_frame: u32,
        bytes_per_sample: u32,
    },
    /// Its rate, channels and bits replace the version 0 fields
    QuickTimeV2 {
        sample_rate: f64,
        channels: u32,
        bits_per_channel: u32,
        format_flags: u32,
        bytes_per_packet: u32,
        frames_per_packet: u32,
    },
}

/// The body of an `stsd`, for a track of `handler` whose runs of `stsc`
/// name the entries `named`. A sound entry of version 1 or 2 takes
/// QuickTime's layout in a QuickTime file, and in any file under an `stsd`
/// of version 0, as ffmpeg reads it (`mov.c`, `mov_parse_stsd_audio`). An
/// `stsd` of no entries fails, as it fails ffmpeg's read of the file
pub(super) fn parse_stsd(
    body: &[u8],
    path: &BoxPath,
    handler: FourCc,
    quicktime: bool,
    named: &[u32],
) -> Result<SampleDescriptions, Mp4Error> {
    let mut fields = Fields::new(body, path);
    let (version, _) = fields.version_and_flags()?;
    let count = fields.u32()?;
    if count == 0 {
        return Err(path.malformed("it has no entries"));
    }

    let mut entries = children(fields.rest(), path);
    let mut next_entry = |n: u32| match entries.next() {
        Some(entry) => entry,
        None => Err(path.malformed(format!("it holds {n} of its {count} entries"))),
    };
    let one_named = match named {
        [one] if (1..=count).contains(one) => Some(*one),
        _ => None,
    };
    let number = one_named.unwrap_or(1);
    let mut in_use = None;
    let mut any_encrypted = false;
    // the other entries are only counted and looked at for encryption
    for n in 0..count {
        let entry = next_entry(n)?;
        any_encrypted |= is_encrypted(entry.kind);
        if n + 1 == number {
            in_use = Some(entry);
        }
    }

    let entry = in_use.expect("the entry in use is one of the count");
    let encrypted = match one_named {
        Some(_) => is_encrypted(entry.kind),
        None => any_encrypted,
    };
    let quicktime_sound = quicktime || version == 0;
    let in_use = parse_entry(entry, &path.child(entry.kind), handler, quicktime_sound)?;

    Ok(SampleDescriptions {
        in_use,
        number,
        count,
        encrypted,
    })
}

fn is_encrypted(fourcc: FourCc) -> bool {
    matches!(&fourcc.0, b"encv" | b"enca")
}

fn parse_entry(
    entry: ChildBox,
    path: &BoxPath,
    handler: FourCc,
    quicktime_sound: bool,
) -> Result<SampleEntry, Mp4Error> {
    let mut fields = Fields::new(entry.body, path);
    fields.skip(6)?;
    let data_reference_index = fields.u16()?;
    let (entry_fields, boxes) = match (&handler.0, &entry.kind.0) {
        (b"vide", _) => (
            EntryFields::Visual(visual_fields(&mut fields)?),
            fields.rest(),
        ),
        (b"soun", _) => (
            EntryFields::Sound(sound_fields(&mut fields, quicktime_sound)?),
            fields.rest(),
        ),
        (_, b"tx3g") => (
            EntryFields::Other(fields.take(TIMED_TEXT_FIELDS)?.to_vec()),
            fields.rest(),
        ),
        (_, b"mp4s" | b"wvtt") => (EntryFields::Other(Vec::new()), fields.rest()),
        _ => (EntryFields::Other(fields.rest().to_vec()), &[][..]),
    };
    children(boxes, path).try_for_each(|child| child.map(drop))?;

    Ok(SampleEntry {
        fourcc: entry.kind,
        data_reference_index,
        fields: entry_fields,
        boxes: boxes.to_vec(),
        body: entry.body.to_vec(),
    })
}

/// The fields of a visual sample entry after its data reference index
fn visual_fields(fields: &mut Fields) -> Result<VisualFields, Mp4Error> {
    // the version, revision, vendor and qualities
    fields.skip(16)?;
    let width = fields.u16()?;
    let height = fields.u16()?;
    // the resolutions, the data size, the frame count and the compressor's name
    fields.skip(4 + 4 + 4 + 2 + 32)?;
    let depth = fields.u16()?;
    // the colour table's id
    fields.skip(2)?;

    Ok(VisualFields {
        width,
        height,
        depth,
    })
}

/// The fields of a sound sample entry after its data reference index.
/// `quicktime` reads version 1 and 2 fields, which ISO's own version 1
/// entry does not have
fn sound_fields(fields: &mut Fields, quicktime: bool) -> Result<SoundFields, Mp4Error> {
    let version = fields.u16()?;
    // the revision and the vendor
    fields.skip(6)?;
    let channels = fields.u16()?;
    let sample_size = fields.u16()?;
    let compression_id = fields.i16()?;
    // the packet size
    fields.skip(2)?;
    let sample_rate = fields.u32()?;

    let extension = match (quicktime, version) {
        (true, 1) => SoundExtension::QuickTimeV1 {
            samples_per_packet: fields.u32()?,
            bytes_per_packet: fields.u32()?,
            bytes_per_frame: fields.u32()?,
            bytes_per_sample: fields.u32()?,
        },
        (true, 2) => {
            // the size of the fields
            fields.skip(4)?;
            let sample_rate = f64::from_bits(fields.u64()?);
            let channels = fields.u32()?;
            // always 0x7F000000
            fields.skip(4)?;
            SoundExtension::QuickTimeV2 {
                sample_rate,
                channels,
                bits_per_channel: fields.u32()?,
                format_flags: fields.u32()?,
                bytes_per_packet: fields.u32()?,
                frames_per_packet: fields.u32()?,
            }
        }
        _ => SoundExtension::Absent,
    };

    Ok(SoundFields {
        version,
        channels,
        sample_size,
        compression_id,
        sample_rate,
        extension,
    })
}
