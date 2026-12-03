//! The ADTS frame parser, held against ISO/IEC 13818-7, 6.2, on headers
//! written field by field, and the read of a stream of frames: junk, tags,
//! a change of configuration and a cut

use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;

use super::adts::{AdtsHeader, Configuration, Found, next_frame};

/// The fields of an ADTS header that a test sets. The rest are 0, but for
/// adts_buffer_fullness, which is 0x7FF
#[derive(Clone, Copy)]
pub(super) struct Fields {
    pub(super) mpeg2: bool,
    pub(super) protection_absent: bool,
    pub(super) profile: u32,
    pub(super) sampling_frequency_index: u32,
    pub(super) channel_configuration: u32,
    pub(super) frame_length: usize,
    pub(super) number_of_raw_data_blocks_in_frame: u32,
}

/// AAC LC at 48 kHz in stereo, without a CRC, in a frame of one raw data
/// block of `frame_length` bytes
pub(super) fn lc_48k_stereo(frame_length: usize) -> Fields {
    Fields {
        mpeg2: false,
        protection_absent: true,
        profile: 1,
        sampling_frequency_index: 3,
        channel_configuration: 2,
        frame_length,
        number_of_raw_data_blocks_in_frame: 0,
    }
}

/// The adts_fixed_header and the adts_variable_header of `fields`, in the
/// order and the widths of ISO/IEC 13818-7, 6.2
pub(super) fn header(fields: Fields) -> Vec<u8> {
    let mut w = BitstreamIoWriter::with_capacity(7);
    let mut put = |bits: u32, value: u32| w.write_var(bits, value).unwrap();
    put(12, 0xFFF);
    put(1, u32::from(fields.mpeg2));
    // layer
    put(2, 0);
    put(1, u32::from(fields.protection_absent));
    put(2, fields.profile);
    put(4, fields.sampling_frequency_index);
    // private_bit
    put(1, 0);
    put(3, fields.channel_configuration);
    // original_copy, home, copyright_identification_bit and _start
    put(4, 0);
    put(13, fields.frame_length as u32);
    put(11, 0x7FF);
    put(2, fields.number_of_raw_data_blocks_in_frame);

    w.into_inner()
}

/// A frame of `fields` whose raw data is `fill` over and over. `fill` is
/// not 0xFF, so no syncword lies in it
fn frame(fields: Fields, fill: u8) -> Vec<u8> {
    let mut bytes = header(fields);
    bytes.resize(fields.frame_length, fill);

    bytes
}

fn parsed(fields: Fields) -> AdtsHeader {
    AdtsHeader::parse(&header(fields)).unwrap()
}

/// The rates of the sampling frequency indexes (ISO/IEC 14496-3, table
/// 1.18)
#[test]
fn each_sampling_frequency_index_names_its_rate() {
    let rates = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    for (index, rate) in rates.into_iter().enumerate() {
        let fields = Fields {
            sampling_frequency_index: index as u32,
            ..lc_48k_stereo(100)
        };
        let configuration = parsed(fields).configuration;
        assert_eq!(configuration.sampling_frequency_index, index as u8);
        assert_eq!(configuration.sampling_frequency(), rate, "index {index}");
    }

    // 13 and 14 are reserved. 15 escapes to a rate the header has no room
    // for
    for index in [13, 14, 15] {
        let fields = Fields {
            sampling_frequency_index: index,
            ..lc_48k_stereo(100)
        };
        assert_eq!(AdtsHeader::parse(&header(fields)), None, "index {index}");
    }
}

#[test]
fn each_channel_configuration_is_read_with_the_profile_and_the_id() {
    for channel_configuration in 0..8 {
        let fields = Fields {
            channel_configuration,
            ..lc_48k_stereo(100)
        };
        let read = parsed(fields).configuration.channel_configuration;
        assert_eq!(read, channel_configuration as u8);
    }

    for profile in 0..4 {
        for mpeg2 in [false, true] {
            let fields = Fields {
                profile,
                mpeg2,
                ..lc_48k_stereo(100)
            };
            let read = parsed(fields);
            assert_eq!(
                (read.configuration.profile, read.mpeg2),
                (profile as u8, mpeg2)
            );
        }
    }
}

/// adts_frame: a frame of one raw data block without a CRC holds the
/// header, then the block. With protection_absent 0, the CRC of
/// adts_error_check stands between them
#[test]
fn a_frame_with_a_crc_has_two_bytes_more_ahead_of_its_raw_data() {
    let plain = parsed(lc_48k_stereo(100));
    assert_eq!((plain.protected, plain.frame_length), (false, 100));
    assert_eq!(plain.raw_data(), 7..100);

    let protected = parsed(Fields {
        protection_absent: false,
        ..lc_48k_stereo(100)
    });
    assert!(protected.protected);
    assert_eq!(protected.raw_data(), 9..100);
}

/// number_of_raw_data_blocks_in_frame counts the blocks less one. Ahead of
/// the blocks of a frame with CRCs stands adts_header_error_check: a
/// raw_data_block_position for each block but the first, then a CRC
#[test]
fn a_frame_of_several_raw_data_blocks_says_how_many() {
    let four = Fields {
        number_of_raw_data_blocks_in_frame: 3,
        ..lc_48k_stereo(400)
    };
    assert_eq!(parsed(four).raw_data_blocks, 4);
    assert_eq!(parsed(four).raw_data().start, 7);

    let protected = Fields {
        protection_absent: false,
        ..four
    };
    assert_eq!(parsed(protected).raw_data().start, 7 + 3 * 2 + 2);
}

#[test]
fn a_frame_shorter_than_its_header_is_no_frame() {
    assert_eq!(AdtsHeader::parse(&header(lc_48k_stereo(6))), None);
    assert!(AdtsHeader::parse(&header(lc_48k_stereo(7))).is_some());
    let protected = |frame_length| Fields {
        protection_absent: false,
        ..lc_48k_stereo(frame_length)
    };
    assert_eq!(AdtsHeader::parse(&header(protected(8))), None);
    assert!(AdtsHeader::parse(&header(protected(9))).is_some());
}

/// A header starts with the syncword 0xFFF, and its layer is always 0
#[test]
fn bytes_without_the_syncword_or_of_another_layer_hold_no_header() {
    let good = header(lc_48k_stereo(100));
    assert!(AdtsHeader::parse(&good).is_some());

    let mut lost = good.clone();
    lost[1] &= 0x7F;
    assert_eq!(AdtsHeader::parse(&lost), None);
    let mut layer_1 = good.clone();
    layer_1[1] |= 0x02;
    assert_eq!(AdtsHeader::parse(&layer_1), None);
    assert_eq!(AdtsHeader::parse(&good[..6]), None);
}

const STEREO_48K: Configuration = Configuration {
    profile: 1,
    sampling_frequency_index: 3,
    channel_configuration: 2,
};

/// Two frames of the stream, the second a byte longer
fn two_frames() -> Vec<u8> {
    [
        frame(lc_48k_stereo(50), 0x11),
        frame(lc_48k_stereo(51), 0x22),
    ]
    .concat()
}

#[test]
fn a_stream_is_read_frame_after_frame() {
    let bytes = two_frames();

    let Found::Frame { at: 0, header } = next_frame(&bytes, true, None) else {
        panic!("{:?}", next_frame(&bytes, true, None));
    };
    assert_eq!(header.configuration, STEREO_48K);
    let second = next_frame(&bytes[50..], true, Some(STEREO_48K));
    assert!(matches!(second, Found::Frame { at: 0, header } if header.frame_length == 51));
    assert_eq!(
        next_frame(&bytes[101..], true, Some(STEREO_48K)),
        Found::End { at: 0 }
    );
}

#[test]
fn bytes_between_frames_that_hold_no_header_are_passed_over() {
    let bytes = [&[1, 2, 3, 0xFF, 0x00][..], &two_frames()].concat();

    let found = next_frame(&bytes, true, Some(STEREO_48K));
    assert!(matches!(found, Found::Frame { at: 5, .. }), "{found:?}");
}

/// A syncword in junk starts a header of another configuration, here 96 kHz
/// and no channels. Its frame ends where no header starts. mkvmerge takes
/// such a header for a frame, and loses the frames it covers [measured]
#[test]
fn a_false_syncword_in_junk_is_passed_over() {
    let false_header = [0xFF, 0xF1, 0x00, 0x00, 0x04, 0x00, 0x00];
    let bytes = [&false_header[..], &two_frames()].concat();

    let found = next_frame(&bytes, true, Some(STEREO_48K));
    assert!(matches!(found, Found::Frame { at: 7, .. }), "{found:?}");
}

/// A header of another configuration whose frame ends where a frame of the
/// stream starts is junk: no header of its own configuration bears it out
#[test]
fn a_false_syncword_whose_frame_ends_at_a_frame_of_the_stream_is_passed_over() {
    let false_header = header(Fields {
        sampling_frequency_index: 4,
        ..lc_48k_stereo(10)
    });
    let bytes = [&false_header[..], &[0x5A; 3], &two_frames()].concat();

    let found = next_frame(&bytes, true, Some(STEREO_48K));
    assert!(matches!(found, Found::Frame { at: 10, .. }), "{found:?}");
}

/// The stream's first frame has no configuration to be held against. It
/// is borne out by the header that follows it
#[test]
fn the_first_frame_is_one_that_another_header_follows() {
    // a header of 44.1 kHz whose frame ends inside the first real frame
    let false_header = header(Fields {
        sampling_frequency_index: 4,
        ..lc_48k_stereo(20)
    });
    let bytes = [&false_header[..], &two_frames()].concat();

    let found = next_frame(&bytes, true, None);
    assert!(matches!(found, Found::Frame { at: 7, header } if header.configuration == STEREO_48K));
}

#[test]
fn a_frame_of_another_configuration_that_a_frame_bears_out_is_a_change() {
    let mono_44k = |frame_length| Fields {
        sampling_frequency_index: 4,
        channel_configuration: 1,
        ..lc_48k_stereo(frame_length)
    };
    let bytes = [frame(mono_44k(40), 0x11), frame(mono_44k(40), 0x11)].concat();

    let found = next_frame(&bytes, true, Some(STEREO_48K));
    assert!(
        matches!(found, Found::Changed { at: 0, header } if header.configuration.sampling_frequency() == 44100)
    );
    // a last frame ends where the file does
    let found = next_frame(&bytes[40..], true, Some(STEREO_48K));
    assert!(matches!(found, Found::Changed { at: 0, .. }), "{found:?}");
}

#[test]
fn a_frame_that_runs_past_the_files_end_is_cut_short() {
    let bytes = two_frames();
    let cut = &bytes[..bytes.len() - 10];

    let found = next_frame(&cut[50..], true, Some(STEREO_48K));
    assert_eq!(found, Found::CutShort { at: 0 });
    // more of the file may hold the rest
    assert_eq!(
        next_frame(&cut[50..], false, Some(STEREO_48K)),
        Found::More { at: 0 }
    );
}

#[test]
fn a_frame_whose_end_is_not_read_yet_waits_for_more() {
    let bytes = two_frames();

    assert_eq!(
        next_frame(&bytes[..30], false, Some(STEREO_48K)),
        Found::More { at: 0 }
    );
    // the first frame waits for the header after it too
    assert_eq!(next_frame(&bytes[..53], false, None), Found::More { at: 0 });
    assert!(matches!(
        next_frame(&bytes[..57], false, None),
        Found::Frame { at: 0, .. }
    ));
}

/// An ID3v2 tag is 10 bytes of header and the size its header gives in
/// four bytes of seven bits, then 10 bytes of footer where its flags say
/// so (ID3v2.4.0, 3.1)
#[test]
fn an_id3v2_tag_ahead_of_a_frame_is_passed_over_whole() {
    let tag = [b"ID3", &[4, 0, 0], &[0, 0, 0x01, 0x02][..]].concat();
    let bytes = [&tag[..], &[0xFF; 130], &two_frames()].concat();

    let found = next_frame(&bytes, true, None);
    assert_eq!(
        found,
        Found::Tag {
            at: 0,
            length: 10 + 0x82
        }
    );

    // the read of the file tells what follows a tag past the bytes
    let with_footer = [b"ID3", &[4, 0, 0x10], &[0, 0, 0, 5][..]].concat();
    let found = next_frame(&with_footer, false, None);
    assert_eq!(
        found,
        Found::TagPastTheBytes {
            at: 0,
            length: 10 + 5 + 10
        }
    );
}

/// An ID3v1 tag is the last 128 bytes of a file, and starts with `TAG`
#[test]
fn an_id3v1_tag_at_the_files_end_is_passed_over() {
    let mut tag = b"TAG".to_vec();
    tag.resize(128, 0x20);
    let bytes = [two_frames(), tag.clone()].concat();

    let found = next_frame(&bytes[101..], true, Some(STEREO_48K));
    assert_eq!(found, Found::Tag { at: 0, length: 128 });
    // a frame that the tag follows is borne out by it
    let found = next_frame(&bytes[50..], true, None);
    assert!(matches!(found, Found::Frame { at: 0, header } if header.frame_length == 51));
}

/// An ID3v2 header of `size` bytes after it, which bytes of 0x5A follow
fn id3v2(size: usize, body: usize) -> Vec<u8> {
    let syncsafe = [21, 14, 7, 0].map(|shift| ((size >> shift) & 0x7F) as u8);

    [&b"ID3"[..], &[4, 0, 0], &syncsafe, &vec![0x5A; body]].concat()
}

/// A tag's header after the stream's first frame, then two frames of the
/// stream
fn marked(tag: &[u8]) -> Vec<u8> {
    [&two_frames()[..50], tag, &two_frames()].concat()
}

/// A tag is one where a frame of the stream, another tag or the file's end
/// lies at its end. Here a frame follows the tag, a tag of 20 bytes after
/// its header
#[test]
fn a_tag_midway_that_a_frame_follows_is_passed_over_whole() {
    let bytes = marked(&id3v2(20, 20));

    let found = next_frame(&bytes[50..], true, Some(STEREO_48K));
    assert_eq!(found, Found::Tag { at: 0, length: 30 });

    // another tag follows the first
    let bytes = marked(&[id3v2(20, 20), id3v2(0, 0)].concat());
    let found = next_frame(&bytes[50..], true, Some(STEREO_48K));
    assert_eq!(found, Found::Tag { at: 0, length: 30 });
}

/// The letters `ID3` and the 7 bytes after them claim 0x0FFFFFFF bytes, far
/// more than the file holds. They hold no frame, and the next frame starts
/// after them
#[test]
fn a_marker_that_claims_more_than_the_file_holds_is_no_tag() {
    let marker = [&b"ID3"[..], &[4, 0, 0], &[0x7F; 4]].concat();
    let bytes = marked(&marker);

    let found = next_frame(&bytes[50..], true, Some(STEREO_48K));
    assert!(matches!(found, Found::Frame { at: 10, .. }), "{found:?}");
    // more of the file tells what lies at the claimed end
    let found = next_frame(&bytes[50..], false, Some(STEREO_48K));
    assert!(matches!(found, Found::TagPastTheBytes { at: 0, .. }));
}

/// A marker that claims 30 bytes ends inside the frame after it. The
/// letters hold no frame, and the frame after them is read whole
#[test]
fn a_marker_whose_claim_ends_inside_a_frame_is_no_tag() {
    let marker = id3v2(20, 0);
    let bytes = marked(&marker);

    let found = next_frame(&bytes[50..], true, Some(STEREO_48K));
    assert!(matches!(found, Found::Frame { at: 10, header } if header.frame_length == 50));
}

/// A tag that claims 100 bytes of which the file holds 40 is no tag. Its
/// bytes hold no frame
#[test]
fn a_tag_that_the_files_end_cuts_is_no_tag() {
    let bytes = [two_frames(), id3v2(100, 40)].concat();

    let found = next_frame(&bytes[101..], true, Some(STEREO_48K));
    assert_eq!(found, Found::End { at: 50 });
}

/// Ahead of the stream's first frame, a frame of any configuration bears a
/// tag out. Bytes that start no frame do not
#[test]
fn a_tag_ahead_of_the_first_frame_is_one_that_a_frame_follows() {
    let bytes = [id3v2(5, 5), two_frames()].concat();
    assert_eq!(
        next_frame(&bytes, true, None),
        Found::Tag { at: 0, length: 15 }
    );

    let bytes = [id3v2(5, 8), two_frames()].concat();
    let found = next_frame(&bytes, true, None);
    assert!(matches!(found, Found::Frame { at: 18, .. }), "{found:?}");
}
