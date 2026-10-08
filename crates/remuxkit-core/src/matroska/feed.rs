use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use super::copy::{read_data, unknown_size, write_block};
use super::ebml::{
    Child, Header, children, rebuild, uint_child, write_element, write_uint, write_uint_like,
    write_vint,
};
use super::id;
use super::{Error, Frame, FrameBuf};

/// The number a fed track has in its feed
const FED_TRACK_NUMBER: u64 = 1;

/// The flag of a SimpleBlock that holds a keyframe
const KEYFRAME: u8 = 0x80;

/// The next bytes of the feed of one encode
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FeedPart {
    /// The source track the encode reads
    pub(crate) from: u64,
    pub(crate) bytes: Vec<u8>,
    /// How many blocks of the track `bytes` holds
    pub(crate) block_count: u64,
    /// The time and the frame of each of those blocks, for a track whose
    /// frames the copy hands out. The time is in the source's ticks. Empty
    /// for any other track
    pub(crate) frames: Vec<(u64, FrameBuf)>,
}

/// Writes the start of a feed. A feed is a Matroska stream of one source
/// track, written to ffmpeg's stdin. The start is the EBML header, a
/// Segment of unknown size, Info and Tracks. Info has the source's
/// `timestamp_scale`.
///
/// `entry` is the data of the track's entry in the source. The feed keeps
/// it whole, ContentEncodings included, so ffmpeg reads the track's blocks
/// as it would read them in the source. Only its TrackNumber changes, to
/// `FED_TRACK_NUMBER`
pub(crate) fn write_feed_start(
    out: &mut Vec<u8>,
    timestamp_scale: u64,
    entry: &[u8],
) -> Result<(), Error> {
    let mut ebml = Vec::new();
    write_uint(&mut ebml, id::EBML_VERSION, 1);
    write_uint(&mut ebml, id::EBML_READ_VERSION, 1);
    write_uint(&mut ebml, id::EBML_MAX_ID_LENGTH, 4);
    write_uint(&mut ebml, id::EBML_MAX_SIZE_LENGTH, 8);
    write_element(&mut ebml, id::DOC_TYPE, b"matroska");
    write_uint(&mut ebml, id::DOC_TYPE_VERSION, 4);
    write_uint(&mut ebml, id::DOC_TYPE_READ_VERSION, 2);
    write_element(out, id::EBML, &ebml);

    let segment = Header {
        id: id::SEGMENT,
        size: None,
        size_length: 8,
    };
    segment.write(out);

    let mut info = Vec::new();
    write_uint(&mut info, id::TIMESTAMP_SCALE, timestamp_scale);
    write_element(out, id::INFO, &info);

    let mut tracks = Vec::new();
    let header = Header::new(id::TRACK_ENTRY, 0);
    rebuild(&mut tracks, header, entry, |out, field| {
        match field.header.id {
            id::TRACK_NUMBER => write_uint_like(out, &field, FED_TRACK_NUMBER),
            _ => out.extend_from_slice(field.bytes),
        }
        Ok(())
    })?;
    write_element(out, id::TRACKS, &tracks);

    Ok(())
}

/// Writes a feed cluster with Timestamp `timestamp`. Each of `blocks` is a
/// source SimpleBlock or BlockGroup. Each keeps its time, its lacing and
/// its other fields. Only its track number changes
pub(super) fn write_feed_cluster(
    out: &mut Vec<u8>,
    timestamp: u64,
    blocks: &[Child],
) -> Result<(), Error> {
    let mut cluster = Vec::new();
    write_uint(&mut cluster, id::TIMESTAMP, timestamp);
    for block in blocks {
        write_block(&mut cluster, block, FED_TRACK_NUMBER, None, None)?;
    }
    write_element(out, id::CLUSTER, &cluster);

    Ok(())
}

/// Writes a feed cluster of one frame. The cluster's Timestamp is
/// `timestamp`, and the frame's SimpleBlock is at relative time 0.
/// `keyframe` sets the block's keyframe flag
pub(crate) fn write_feed_frame(out: &mut Vec<u8>, timestamp: u64, frame: Frame, keyframe: bool) {
    let mut cluster_start = Vec::new();
    write_uint(&mut cluster_start, id::TIMESTAMP, timestamp);
    // the track number in one byte, the relative time in two, the flags in one
    let block_len = 4 + frame.len();
    let block = Header::new(id::SIMPLE_BLOCK, block_len as u64);
    let cluster_len = cluster_start.len() + block.len() + block_len;

    Header::new(id::CLUSTER, cluster_len as u64).write(out);
    out.extend_from_slice(&cluster_start);
    block.write(out);
    write_vint(out, FED_TRACK_NUMBER, 1);
    out.extend_from_slice(&0_i16.to_be_bytes());
    out.push(if keyframe { KEYFRAME } else { 0 });
    out.extend_from_slice(frame);
}

/// The data of the entry of track `number` in the Matroska file `path`.
/// The entry is read from the file's first Tracks, which comes before its
/// first Cluster
pub(crate) fn read_track_entry(path: &Path, number: u64) -> Result<Vec<u8>, Error> {
    let mut input = BufReader::new(File::open(path)?);
    let not_matroska = || Error::Format("the input is not a Matroska file".to_owned());
    let ebml = Header::read(&mut input)?.filter(|header| header.id == id::EBML);
    skip(&mut input, ebml.ok_or_else(not_matroska)?)?;
    let segment = Header::read(&mut input)?.filter(|header| header.id == id::SEGMENT);
    segment.ok_or_else(not_matroska)?;

    while let Some(header) = Header::read(&mut input)? {
        match header.id {
            id::TRACKS => {
                let tracks = read_data(&mut input, header)?;
                let entries = children(&tracks)?;
                for entry in entries
                    .iter()
                    .filter(|child| child.header.id == id::TRACK_ENTRY)
                {
                    let fields = children(entry.data)?;
                    if uint_child(&fields, id::TRACK_NUMBER)? == Some(number) {
                        return Ok(entry.data.to_vec());
                    }
                }

                return Err(Error::Format(format!("the file has no track {number}")));
            }
            id::CLUSTER => break,
            _ => skip(&mut input, header)?,
        }
    }

    Err(Error::Format(
        "the file has no Tracks before its first Cluster".to_owned(),
    ))
}

/// Reads past the element of `header`
fn skip(input: &mut BufReader<File>, header: Header) -> Result<(), Error> {
    let size = header.size.ok_or_else(|| unknown_size(header.id))?;
    let size = i64::try_from(size)
        .map_err(|_| Error::Format(format!("element {:#x} is too large", header.id)))?;
    input.seek_relative(size)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Element, block, cluster, matroska_hevc, track_entry};

    #[test]
    fn a_feed_starts_a_segment_of_unknown_size_for_one_track() {
        let encodings = Element::Data(id::CONTENT_ENCODINGS, vec![1, 2, 3]);
        let entry = track_entry(7, 107, vec![encodings.clone()]).data();
        let mut start = Vec::new();
        write_feed_start(&mut start, 20_832, &entry).unwrap();

        let ebml = Header::parse(&start).unwrap();
        let segment_at = ebml.len() + ebml.size.unwrap() as usize;
        let segment = Header::parse(&start[segment_at..]).unwrap();
        assert_eq!((segment.id, segment.size), (id::SEGMENT, None));

        // Info with the scale, then Tracks with the entry as track 1
        let scale = Element::uint(id::TIMESTAMP_SCALE, 20_832);
        let info = Element::Master(id::INFO, vec![scale]);
        let tracks = Element::Master(id::TRACKS, vec![track_entry(1, 107, vec![encodings])]);
        let expected = [info.bytes(), tracks.bytes()].concat();
        assert_eq!(start[segment_at + segment.len()..], expected);
    }

    #[test]
    fn a_frame_goes_in_a_cluster_of_its_own_at_relative_time_0() {
        let mut fed = Vec::new();
        write_feed_frame(&mut fed, 1_234, &[7, 8, 9], true);
        write_feed_frame(&mut fed, 1_276, &[10], false);

        let (keyframe, other) = (0x80, 0);
        let simple_block =
            |flags, frame| Element::Data(id::SIMPLE_BLOCK, block(1, 0, flags, frame));
        let first = cluster(1_234, vec![simple_block(keyframe, &[7, 8, 9])]);
        let second = cluster(1_276, vec![simple_block(other, &[10])]);
        assert_eq!(fed, [first.bytes(), second.bytes()].concat());
    }

    #[test]
    fn a_tracks_entry_is_read_from_the_file_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        std::fs::write(&path, matroska_hevc(&[], &[&[&[0x26, 0x01]]])).unwrap();

        let entry = read_track_entry(&path, 1).unwrap();
        let fields = children(&entry).unwrap();
        assert_eq!(uint_child(&fields, id::TRACK_NUMBER).unwrap(), Some(1));
        let codec = fields.iter().find(|field| field.header.id == id::CODEC_ID);
        assert_eq!(
            codec.map(|field| field.data),
            Some(&b"V_MPEGH/ISO/HEVC"[..])
        );

        let missing = read_track_entry(&path, 2).unwrap_err().to_string();
        assert!(missing.contains("no track 2"), "{missing}");
    }
}
