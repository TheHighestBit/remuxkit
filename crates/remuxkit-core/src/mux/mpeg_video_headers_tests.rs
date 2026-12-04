//! The headers of a stream of ISO/IEC 13818-2 or 11172-2, held against the
//! fields the tests wrote into them

use super::mpeg_video_headers::{
    Coding, PictureExtension, Sequence, Structure, UnreadHeader, headers_of,
    sequence_header_as_mkvmerge_writes_it, starts_at_an_i_picture,
};
use crate::testing::{
    MPEG_23_976, MPEG_25, MPEG_29_97, MPEG_50, MPEG_B_PICTURE, MPEG_BOTTOM_FIELD, MPEG_I_PICTURE,
    MPEG_P_PICTURE, MPEG_TOP_FIELD, Mpeg2Picture, mpeg_group_of_pictures, mpeg1_picture,
    mpeg1_sequence_header, mpeg2_picture, mpeg2_sequence_header,
};

/// User data of six bytes (ISO/IEC 13818-2, 6.2.2.2.2)
const USER_DATA: [u8; 10] = [0, 0, 1, 0xB2, b'u', b's', b'e', b'r', b'!', b'!'];

/// A sequence display extension of video_format 5 and no colour
/// description, of a display of 64 by 48 pixels (ISO/IEC 13818-2,
/// 6.2.2.4): the identifier 2, the format, the flag, fourteen bits of
/// width, a marker bit and fourteen bits of height
const SEQUENCE_DISPLAY_EXTENSION: [u8; 9] = [0, 0, 1, 0xB5, 0x2A, 0x01, 0x02, 0x01, 0x80];

/// The bytes after the start code of the first extension of `stream`
fn first_extension_of(stream: &mut [u8]) -> &mut [u8] {
    let at = stream.windows(4).position(|code| code == [0, 0, 1, 0xB5]);

    &mut stream[at.unwrap() + 4..]
}

/// A sequence header's frame_rate_code names the rate (ISO/IEC 13818-2,
/// table 6-4). A sequence extension scales it by frame_rate_extension_n + 1
/// over frame_rate_extension_d + 1 (6.3.3), and states progressive_sequence.
/// A sequence of ISO/IEC 11172-2 has no extension and holds frames alone
#[test]
fn a_sequence_header_and_its_extension_state_the_rate_and_whether_the_frames_are_progressive() {
    let mpeg1 = headers_of(&mpeg1_sequence_header(MPEG_25)).unwrap();
    let expected = Sequence {
        frame_rate: (25, 1),
        extended: false,
        progressive: true,
    };
    assert_eq!(mpeg1.sequence, Some(expected));

    let interlaced = headers_of(&mpeg2_sequence_header(MPEG_29_97, false)).unwrap();
    let expected = Sequence {
        frame_rate: (30_000, 1001),
        extended: true,
        progressive: false,
    };
    assert_eq!(interlaced.sequence, Some(expected));

    // frame_rate_extension_n of 1 and frame_rate_extension_d of 0: twice
    // the rate
    let mut doubled = mpeg2_sequence_header(MPEG_23_976, true);
    first_extension_of(&mut doubled)[5] = 1 << 5;
    let expected = Sequence {
        frame_rate: (48_000, 1001),
        extended: true,
        progressive: true,
    };
    assert_eq!(headers_of(&doubled).unwrap().sequence, Some(expected));

    // frame_rate_extension_n of 0 and frame_rate_extension_d of 1: half the
    // rate
    let mut halved = mpeg2_sequence_header(MPEG_50, true);
    first_extension_of(&mut halved)[5] = 1;
    let expected = Sequence {
        frame_rate: (50, 2),
        extended: true,
        progressive: true,
    };
    assert_eq!(headers_of(&halved).unwrap().sequence, Some(expected));
}

/// A picture header states temporal_reference and picture_coding_type, and
/// its picture coding extension picture_structure, top_field_first and
/// repeat_first_field (ISO/IEC 13818-2, 6.2.3 and 6.2.3.1). A packet holds
/// the two fields of a frame in their order. A picture of ISO/IEC 11172-2
/// has no coding extension
#[test]
fn each_picture_of_a_packet_states_its_order_its_coding_and_its_fields() {
    let bottom = Mpeg2Picture::field(517, MPEG_I_PICTURE, MPEG_BOTTOM_FIELD);
    let top = Mpeg2Picture::field(517, MPEG_P_PICTURE, MPEG_TOP_FIELD).with_fields(true, false);
    let packet = [
        mpeg_group_of_pictures(true),
        mpeg2_picture(bottom.with_fields(false, false)),
        mpeg2_picture(top),
    ]
    .concat();
    let headers = headers_of(&packet).unwrap();
    assert_eq!(headers.sequence, None);
    assert_eq!(headers.picture_count, 2);
    let [Some(first), Some(second)] = headers.pictures else {
        panic!("{headers:?}");
    };
    assert_eq!(
        (first.temporal_reference, first.coding),
        (517, Coding::Intra)
    );
    let extension = PictureExtension {
        structure: Structure::BottomField,
        top_field_first: false,
        repeat_first_field: false,
    };
    assert_eq!(first.extension, Some(extension));
    assert_eq!(second.coding, Coding::Predictive);
    assert_eq!(
        second.extension.map(|extension| extension.structure),
        Some(Structure::TopField)
    );

    let repeated = Mpeg2Picture::frame(3, MPEG_B_PICTURE).with_fields(true, true);
    let [Some(frame), None] = headers_of(&mpeg2_picture(repeated)).unwrap().pictures else {
        panic!("one picture");
    };
    let extension = PictureExtension {
        structure: Structure::Frame,
        top_field_first: true,
        repeat_first_field: true,
    };
    assert_eq!(
        (frame.coding, frame.extension),
        (Coding::Bidirectional, Some(extension))
    );

    let mpeg1 = headers_of(&mpeg1_picture(9, MPEG_P_PICTURE)).unwrap();
    let [Some(picture), None] = mpeg1.pictures else {
        panic!("one picture");
    };
    assert_eq!((picture.temporal_reference, picture.extension), (9, None));
}

/// A packet's third and later pictures are counted. A frame is one
/// picture or two fields
#[test]
fn a_packet_counts_each_of_its_pictures() {
    let frame = mpeg2_picture(Mpeg2Picture::frame(0, MPEG_I_PICTURE));
    let headers = headers_of(&[frame.clone(), frame.clone(), frame].concat()).unwrap();
    assert_eq!(headers.picture_count, 3);
    assert!(headers.pictures.iter().all(Option::is_some));
}

/// A header cut short does not read, nor does a frame_rate_code that
/// table 6-4 forbids or reserves, nor a picture_coding_type other than I,
/// P or B. A D picture of ISO/IEC 11172-2 is of type 4
#[test]
fn a_header_cut_short_or_of_a_reserved_value_does_not_read() {
    let picture = mpeg2_picture(Mpeg2Picture::frame(0, MPEG_I_PICTURE));
    // the picture header's first byte alone
    assert_eq!(headers_of(&picture[..5]), Err(UnreadHeader::Picture));
    // the picture coding extension's start code and three bytes after it
    let extension = picture.windows(4).position(|code| code == [0, 0, 1, 0xB5]);
    let cut = &picture[..extension.unwrap() + 7];
    assert_eq!(headers_of(cut), Err(UnreadHeader::PictureCodingExtension));

    let mut forbidden = mpeg1_sequence_header(MPEG_25);
    forbidden[7] &= 0xF0;
    assert_eq!(headers_of(&forbidden), Err(UnreadHeader::Sequence));
    let mut reserved = mpeg1_sequence_header(MPEG_25);
    reserved[7] |= 0x0F;
    assert_eq!(headers_of(&reserved), Err(UnreadHeader::Sequence));
    let sequence = mpeg2_sequence_header(MPEG_25, true);
    assert_eq!(
        headers_of(&sequence[..sequence.len() - 1]),
        Err(UnreadHeader::SequenceExtension)
    );

    let mut d_picture = mpeg1_picture(0, MPEG_I_PICTURE);
    // picture_coding_type is the three bits after the ten bits of
    // temporal_reference
    d_picture[5] = (d_picture[5] & !0x38) | 4 << 3;
    assert_eq!(headers_of(&d_picture), Err(UnreadHeader::PictureCoding(4)));
}

/// mkvmerge's CodecPrivate of a stream is its first sequence header with
/// its sequence extension and its sequence display extension, each up to
/// the next start code. The user data between them and the zero bytes
/// ahead of the header are left out [measured, mkvmerge v100]
#[test]
fn mkvmerge_writes_the_sequence_header_with_its_two_extensions_alone() {
    let sequence = mpeg2_sequence_header(MPEG_25, false);
    let stream = [
        &[0, 0, 0, 0][..],
        &sequence,
        &USER_DATA,
        &SEQUENCE_DISPLAY_EXTENSION,
        &mpeg_group_of_pictures(true),
        &mpeg2_picture(Mpeg2Picture::frame(0, MPEG_I_PICTURE)),
    ]
    .concat();
    let expected = [&sequence[..], &SEQUENCE_DISPLAY_EXTENSION].concat();
    assert_eq!(
        sequence_header_as_mkvmerge_writes_it(&stream),
        Some(expected)
    );

    // a stream of ISO/IEC 11172-2 straight into its first picture
    let mpeg1 = mpeg1_sequence_header(MPEG_25);
    let stream = [mpeg1.clone(), mpeg1_picture(0, MPEG_I_PICTURE)].concat();
    assert_eq!(sequence_header_as_mkvmerge_writes_it(&stream), Some(mpeg1));

    // the header ends where a group of pictures or a sequence header starts
    let grouped = [sequence.clone(), mpeg_group_of_pictures(true)].concat();
    let expected = Some(sequence.clone());
    assert_eq!(sequence_header_as_mkvmerge_writes_it(&grouped), expected);
    let twice = [
        sequence.clone(),
        sequence.clone(),
        mpeg_group_of_pictures(true),
    ]
    .concat();
    assert_eq!(sequence_header_as_mkvmerge_writes_it(&twice), expected);

    // bytes that end ahead of the first group or picture do not tell where
    // the last extension ends
    assert_eq!(sequence_header_as_mkvmerge_writes_it(&sequence), None);
    let without = [
        mpeg_group_of_pictures(true),
        mpeg1_picture(0, MPEG_I_PICTURE),
    ]
    .concat();
    assert_eq!(sequence_header_as_mkvmerge_writes_it(&without), None);
}

/// A stream starts at an I picture where a sequence header lies ahead of
/// its first picture and that picture is an I picture. Zero bytes ahead of
/// the header do not count
#[test]
fn a_stream_starts_at_an_i_picture_behind_a_sequence_header() {
    let sequence = mpeg2_sequence_header(MPEG_25, true);
    let group = mpeg_group_of_pictures(false);
    let picture = |coding: u8| mpeg2_picture(Mpeg2Picture::frame(0, coding));
    let intra = [sequence.clone(), group.clone(), picture(MPEG_I_PICTURE)].concat();
    assert!(starts_at_an_i_picture(&intra));
    assert!(starts_at_an_i_picture(&[&[0, 0, 0][..], &intra].concat()));

    for coding in [MPEG_P_PICTURE, MPEG_B_PICTURE] {
        let other = [sequence.clone(), group.clone(), picture(coding)].concat();
        assert!(!starts_at_an_i_picture(&other), "{coding}");
    }
    assert!(!starts_at_an_i_picture(
        &[group, picture(MPEG_I_PICTURE)].concat()
    ));
    // a head that ends ahead of its first picture
    assert!(!starts_at_an_i_picture(&sequence));
    let frames = [
        sequence,
        mpeg2_picture(Mpeg2Picture::frame(0, MPEG_I_PICTURE)),
    ]
    .concat();
    assert!(starts_at_an_i_picture(&frames));
}
