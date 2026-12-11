use std::io::Cursor;
use std::path::Path;

use matroska_demuxer::{Frame, MatroskaFile};
use muxkit::ebml::{Child, children, read_uint};
use muxkit::id;

use super::{Element, block, cluster, matroska};

/// Where a TrackEntry holds the colour of its picture
const COLOUR: &[u32] = &[id::VIDEO, id::COLOUR];

/// Where a TrackEntry holds its mastering display
const MASTERING: &[u32] = &[id::VIDEO, id::COLOUR, id::MASTERING_METADATA];

/// An EBML float element of eight bytes
pub fn float_element(id: u32, value: f64) -> Element {
    Element::Data(id, value.to_be_bytes().to_vec())
}

/// The static HDR10 values of `pq_source`'s SEI, as fields of a
/// TrackEntry for `set_track_entry_fields`. They are a display with P3's
/// primaries and D65's white, from 0.005 to 1000 cd/m², a MaxCLL of 1000
/// and a MaxFALL of 400
pub fn pq_static_values() -> Vec<(&'static [u32], Element)> {
    let coordinates = [
        (id::PRIMARY_R_CHROMATICITY_X, 0.68),
        (id::PRIMARY_R_CHROMATICITY_Y, 0.32),
        (id::PRIMARY_G_CHROMATICITY_X, 0.265),
        (id::PRIMARY_G_CHROMATICITY_Y, 0.69),
        (id::PRIMARY_B_CHROMATICITY_X, 0.15),
        (id::PRIMARY_B_CHROMATICITY_Y, 0.06),
        (id::WHITE_POINT_CHROMATICITY_X, 0.3127),
        (id::WHITE_POINT_CHROMATICITY_Y, 0.329),
        (id::LUMINANCE_MAX, 1000.0),
        (id::LUMINANCE_MIN, 0.005),
    ];
    let mut fields: Vec<(&[u32], Element)> = (coordinates.into_iter())
        .map(|(field, value)| (MASTERING, float_element(field, value)))
        .collect();
    fields.push((COLOUR, Element::uint(id::MAX_CLL, 1000)));
    fields.push((COLOUR, Element::uint(id::MAX_FALL, 400)));

    fields
}

/// Rewrites the Matroska file at `path` with `fields` set in the
/// TrackEntry of track `number`. Each field comes with the masters it lies
/// in below the TrackEntry, such as `[VIDEO, COLOUR]`. A field takes the
/// place of the child of its ID there, or joins the master's children at
/// their end. A master that is missing is added.
///
/// The file loses its SeekHead, its Cues and its Voids, whose positions the
/// edit would make stale. Each master the edit rebuilds loses its CRC-32
pub fn set_track_entry_fields(path: &Path, number: u64, fields: &[(&[u32], Element)]) {
    let file = std::fs::read(path).unwrap();
    let top = children(&file).unwrap();
    let of_id = |id| top.iter().find(|element| element.header.id == id);
    let header = of_id(id::EBML).expect("an EBML header");
    let segment = of_id(id::SEGMENT).expect("a Segment");
    let mut edited = false;
    let mut parts = Vec::new();
    for part in children(segment.data).unwrap() {
        match part.header.id {
            id::SEEK_HEAD | id::CUES | id::VOID => {}
            id::TRACKS => {
                let mut entries = Vec::new();
                for entry in children(part.data).unwrap() {
                    if entry.header.id != id::TRACK_ENTRY || number_of(&entry) != Some(number) {
                        entries.extend(kept(&entry));
                        continue;
                    }

                    let mut entry_fields = as_data(entry.data);
                    for (masters, field) in fields {
                        set_field(&mut entry_fields, masters, field.clone());
                    }

                    entries.push(Element::Master(id::TRACK_ENTRY, entry_fields));
                    edited = true;
                }

                parts.push(Element::Master(id::TRACKS, entries));
            }
            other => parts.push(Element::Data(other, part.data.to_vec())),
        }
    }

    assert!(edited, "{} has no track {number}", path.display());

    let segment = Element::Wide(id::SEGMENT, parts).bytes();
    std::fs::write(path, [header.bytes, &segment].concat()).unwrap();
}

/// A block of a Matroska file of one track: its time in ticks, its flags
/// and its frame. The flags are a SimpleBlock's, the keyframe flag (0x80)
/// and the discardable flag (0x01)
type Block = (u64, u8, Vec<u8>);

/// The blocks of the Matroska file `file` of one track, in file order, its
/// TrackNumber and its TimestampScale. A frame of a BlockGroup is taken for
/// a keyframe, as the frames of sound are
fn blocks_of(file: &[u8]) -> (Vec<Block>, u64, u64) {
    let mut demuxer = MatroskaFile::open(Cursor::new(file)).unwrap();
    let number = demuxer.tracks()[0].track_number().get();
    let timestamp_scale = demuxer.info().timestamp_scale().get();
    let mut frame = Frame::default();
    let mut blocks = Vec::new();
    while demuxer.next_frame(&mut frame).unwrap() {
        let keyframe = frame.is_keyframe.unwrap_or(true);
        let flags = u8::from(keyframe) << 7 | u8::from(frame.is_discardable == Some(true));
        blocks.push((frame.timestamp, flags, std::mem::take(&mut frame.data)));
    }

    (blocks, number, timestamp_scale)
}

/// Writes `to`, a Matroska file of `tracks` and of `blocks` of its track
/// `number`, at ticks of `timestamp_scale` nanoseconds. Each block is the
/// SimpleBlock of a cluster of its own, at its time. A block's data is the
/// frame after its flags, its lacing included. A BlockDuration, a
/// DiscardPadding and the BlockAdditions of the file the blocks are from
/// are not written
fn write_blocks(to: &Path, tracks: Element, number: u64, timestamp_scale: u64, blocks: &[Block]) {
    let info = vec![
        Element::uint(id::TIMESTAMP_SCALE, timestamp_scale),
        Element::Data(id::MUXING_APP, b"test".to_vec()),
        Element::Data(id::WRITING_APP, b"test".to_vec()),
    ];
    let mut written = vec![Element::Master(id::INFO, info), tracks];
    for (time, flags, frame) in blocks {
        let simple = Element::Data(id::SIMPLE_BLOCK, block(number, 0, *flags, frame));
        written.push(cluster(*time, vec![simple]));
    }

    std::fs::write(to, matroska(written)).unwrap();
}

/// Writes `to`, the Matroska file `from` of one track, at ticks of
/// `timestamp_scale` nanoseconds. The track's entry is `from`'s. Its blocks
/// keep their order, their frames and their flags. The block shown `k`th
/// lies `k` frames of `frame_rate` after the first, to the nearest tick.
/// Each block is the SimpleBlock of a cluster of its own, at its time
pub fn with_frames_on_their_rate(
    from: &Path,
    to: &Path,
    timestamp_scale: u64,
    (rate, scale): (u64, u64),
) {
    let file = std::fs::read(from).unwrap();
    let (mut blocks, number, _) = blocks_of(&file);
    let mut shown: Vec<usize> = (0..blocks.len()).collect();
    shown.sort_by_key(|&at| blocks[at].0);
    let tick = u128::from(timestamp_scale);
    for (k, &at) in shown.iter().enumerate() {
        let nanos = k as u128 * 1_000_000_000 * u128::from(scale) / u128::from(rate);
        blocks[at].0 = ((nanos + tick / 2) / tick) as u64;
    }

    write_blocks(to, tracks(&file), number, timestamp_scale, &blocks);
}

/// Writes `to`, the Matroska file `from` of one track whose frames are
/// laced, `per_lace` frames to a SimpleBlock in Xiph lacing (RFC 9559,
/// 10.3.2). The last lace holds the frames left. A lace lies at the time of
/// its first frame, in a cluster of its own, and states no length. The
/// track's entry is `from`'s without its DefaultDuration, so it states no
/// frame's length either. The file's TimestampScale is `from`'s
// TODO: a file as mkvmerge writes sound alone: ticks of a sample's length,
// and a last lace with a DiscardPadding
pub fn with_frames_xiph_laced(from: &Path, to: &Path, per_lace: usize) {
    let file = std::fs::read(from).unwrap();
    let (frames, number, timestamp_scale) = blocks_of(&file);
    let laces: Vec<Block> = (frames.chunks(per_lace))
        .map(|lace| {
            // the count of frames after the first, then each size but the
            // last's, as runs of 255 and the rest
            let mut laced = vec![(lace.len() - 1) as u8];
            for (_, _, data) in &lace[..lace.len() - 1] {
                laced.extend(std::iter::repeat_n(255, data.len() / 255));
                laced.push((data.len() % 255) as u8);
            }

            laced.extend(lace.iter().flat_map(|(_, _, data)| data.iter().copied()));
            // a keyframe, in Xiph lacing
            (lace[0].0, 0x82, laced)
        })
        .collect();
    let tracks = tracks_without_default_durations(&file);

    write_blocks(to, tracks, number, timestamp_scale, &laces);
}

/// Writes `to`, the Matroska file `from` of one track from its block at
/// `first` on, in file order. The blocks keep their times, their frames and
/// their flags. The track's entry and the file's TimestampScale are
/// `from`'s
pub fn with_blocks_from(from: &Path, to: &Path, first: usize) {
    let file = std::fs::read(from).unwrap();
    let (blocks, number, timestamp_scale) = blocks_of(&file);

    write_blocks(to, tracks(&file), number, timestamp_scale, &blocks[first..]);
}

/// The Tracks of the Matroska file `file`, as they are
fn tracks(file: &[u8]) -> Element {
    Element::Data(id::TRACKS, tracks_of(file).to_vec())
}

/// The Tracks of the Matroska file `file`, each entry without its
/// DefaultDuration
fn tracks_without_default_durations(file: &[u8]) -> Element {
    let entries = children(tracks_of(file)).unwrap();
    let entries = entries.iter().filter_map(|entry| {
        if entry.header.id != id::TRACK_ENTRY {
            return kept(entry);
        }

        let mut fields = as_data(entry.data);
        fields.retain(|field| field.id() != id::DEFAULT_DURATION);

        Some(Element::Master(id::TRACK_ENTRY, fields))
    });

    Element::Master(id::TRACKS, entries.collect())
}

/// The data of the Tracks of the Matroska file `file`
fn tracks_of(file: &[u8]) -> &[u8] {
    let top = children(file).unwrap();
    let segment = (top.iter())
        .find(|element| element.header.id == id::SEGMENT)
        .expect("a Segment");
    let parts = children(segment.data).unwrap();
    let tracks = (parts.iter())
        .find(|part| part.header.id == id::TRACKS)
        .expect("a Tracks");

    tracks.data
}

/// The TrackNumber of the TrackEntry `entry`
fn number_of(entry: &Child) -> Option<u64> {
    let fields = children(entry.data).unwrap();
    let number = (fields.iter()).find(|field| field.header.id == id::TRACK_NUMBER)?;

    read_uint(number.data).ok()
}

/// `element` as it is. A CRC-32 goes
fn kept(element: &Child) -> Option<Element> {
    let id = element.header.id;

    (id != id::CRC_32).then(|| Element::Data(id, element.data.to_vec()))
}

/// The children of the master whose data is `data`, each as data. A CRC-32
/// goes
fn as_data(data: &[u8]) -> Vec<Element> {
    children(data).unwrap().iter().filter_map(kept).collect()
}

/// Sets `field` in the master that `masters` lead to from `children`
fn set_field(children: &mut Vec<Element>, masters: &[u32], field: Element) {
    let Some((&master, below)) = masters.split_first() else {
        match children.iter_mut().find(|child| child.id() == field.id()) {
            Some(child) => *child = field,
            None => children.push(field),
        }

        return;
    };

    let at = match children.iter().position(|child| child.id() == master) {
        Some(at) => at,
        None => {
            children.push(Element::Master(master, Vec::new()));
            children.len() - 1
        }
    };
    let mut inner = match &children[at] {
        Element::Data(_, data) => as_data(data),
        Element::Master(_, inner) => inner.clone(),
        other => panic!("{:#x} is no master the edit rebuilds", other.id()),
    };
    set_field(&mut inner, below, field);
    children[at] = Element::Master(master, inner);
}
