use super::copy::write_block;
use super::ebml::{Child, Header, rebuild, write_element, write_uint, write_uint_like};
use super::id;
use super::{Error, FrameBuf};

/// The number a fed track has in its feed
const FED_TRACK_NUMBER: u64 = 1;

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
pub(super) fn write_feed_start(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Element, track_entry};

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
}
