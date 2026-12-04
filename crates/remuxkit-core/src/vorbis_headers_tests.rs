//! A Vorbis track's three headers out of its CodecPrivate, and the block
//! size of its audio packets (the Vorbis I specification, 4.2 and 4.3)

use std::path::Path;

use muxkit::SourceTrack;

use crate::vorbis_headers::{VorbisHeaders, xiph_packets};

/// Where the identification header states its two block sizes, as powers of
/// two: the short one in the low four bits, the long one in the high four
/// (the Vorbis I specification, 4.2.2)
const BLOCK_SIZES_AT: usize = 28;

/// The CodecPrivate of the golden Vorbis track of the extraction's tests
fn golden_codec_private() -> Vec<u8> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/extract/goldens/vorbis.mkv");
    let start = muxkit::read_track_start(&source, 1, 0).unwrap();
    let track = SourceTrack::from_entry(&start.entry).unwrap();

    track.codec_private.unwrap()
}

#[test]
fn xiph_lacing_splits_the_three_headers() {
    let mut laced = vec![2, 255, 1, 3];
    laced.extend([1; 256]);
    laced.extend([2; 3]);
    laced.extend([3; 5]);
    let [first, second, third] = xiph_packets(&laced).unwrap();
    assert_eq!((first.len(), second.len(), third), (256, 3, vec![3; 5]));

    assert!(xiph_packets(&[1, 3, 0, 0, 0]).is_none());
    assert!(xiph_packets(&[2, 3, 3, 0]).is_none());
}

/// The short and the long block are the sizes the identification header
/// states
#[test]
fn the_short_and_long_blocks_are_those_the_identification_header_states() {
    let private = golden_codec_private();
    let headers = VorbisHeaders::parse(&private).unwrap();

    let sizes = headers.packets[0][BLOCK_SIZES_AT];
    assert_eq!(headers.short_block(), 1 << (sizes & 0x0F));
    assert_eq!(headers.long_block(), 1 << (sizes >> 4));
}

/// A packet of no bytes and a header packet, whose first bit is 1, are no
/// audio packets (the Vorbis I specification, 4.3.1), and have no block
/// size
#[test]
fn a_packet_that_is_no_audio_packet_has_no_block_size() {
    let headers = VorbisHeaders::parse(&golden_codec_private()).unwrap();

    assert_eq!(headers.block_size(&[]), None);
    assert_eq!(headers.block_size(&[0x01, 0xFF]), None);
    assert_eq!(headers.block_size(&headers.packets[2]), None);
}
