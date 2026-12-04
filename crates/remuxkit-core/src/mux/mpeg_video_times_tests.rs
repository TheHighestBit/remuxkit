//! The frames of a bare MPEG-1 or MPEG-2 video stream, timed by their
//! headers: held to the nanosecond against the times worked out by hand from
//! the fields of the headers the tests wrote, in the packets ffmpeg's stream
//! would give

use std::time::Duration;

use muxkit::{Packet, TrackEntry, id};

use super::MuxError;
use super::mpeg_video_times::PicturesTimedByHeaders;
use crate::testing::{
    Element, MPEG_25, MPEG_50, MPEG_59_94, MPEG_B_PICTURE, MPEG_BOTTOM_FIELD, MPEG_I_PICTURE,
    MPEG_P_PICTURE, MPEG_SEQUENCE_END, MPEG_TOP_FIELD, Mpeg2Picture, mpeg_group_of_pictures,
    mpeg1_picture, mpeg1_sequence_header, mpeg2_picture, mpeg2_sequence_header, track_entry,
};

/// A frame as the read gives it
#[derive(Debug, Clone, PartialEq, Eq)]
struct Given {
    time: Duration,
    lasts: Option<Duration>,
    keyframe: bool,
    bytes: Vec<u8>,
    codec_state: Option<Vec<u8>>,
}

/// The entry ffmpeg's stream has for a picture of `codec_id`
fn entry_of(codec_id: &[u8]) -> TrackEntry {
    let children = vec![
        Element::uint(id::TRACK_TYPE, 1),
        Element::Data(id::CODEC_ID, codec_id.to_vec()),
    ];

    TrackEntry::from_source(&track_entry(1, 1, children).data()).unwrap()
}

/// Gives `given` each frame the read has a time for
fn take_given(pictures: &mut PicturesTimedByHeaders, given: &mut Vec<Given>) {
    while pictures.next_frame().is_some() {
        let packet = pictures.give_frame(0).unwrap();
        given.push(Given {
            time: packet.time,
            lasts: packet.duration,
            keyframe: packet.keyframe,
            bytes: packet.frames.only().unwrap().to_vec(),
            codec_state: packet.codec_state.map(<[u8]>::to_vec),
        });
    }
}

/// What a read gave: the entry, each frame, and the warnings
type ReadOf = (TrackEntry, Vec<Given>, Vec<String>);

/// The read of a file of `file` bytes whose stream ffmpeg cuts into
/// `packets`, of a picture of `codec_id`, which holds `most_held_bytes` of
/// frames at the most. The read gives each frame it has a time for as soon
/// as it has it
fn read_held_to(
    codec_id: &[u8],
    file: &[u8],
    packets: &[Vec<u8>],
    most_held_bytes: u64,
) -> Result<ReadOf, MuxError> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.m2v");
    std::fs::write(&path, file).unwrap();
    let mut entries = [entry_of(codec_id)];
    let length = file.len() as u64;
    let mut pictures = PicturesTimedByHeaders::new(&mut entries, &["1"], true, &path, length)?;
    pictures.hold_at_most(most_held_bytes);
    assert!(pictures.times(0));
    let mut given = Vec::new();
    for packet in packets {
        pictures.take(0, &Packet::new(Duration::ZERO, packet), "1")?;
        take_given(&mut pictures, &mut given);
    }
    let labels = ["1".to_owned()];
    pictures.end(&labels)?;
    take_given(&mut pictures, &mut given);
    let warnings = pictures.take_warnings(&labels);
    assert_eq!(pictures.take_warnings(&labels), Vec::<String>::new());
    let [entry] = entries;

    Ok((entry, given, warnings))
}

/// The read of a file of `file` bytes whose stream ffmpeg cuts into
/// `packets`, of a picture of `codec_id`: the entry and each frame given.
/// The read warns of nothing
fn read_with(
    codec_id: &[u8],
    file: &[u8],
    packets: &[Vec<u8>],
) -> Result<(TrackEntry, Vec<Given>), MuxError> {
    let (entry, given, warnings) = read_held_to(codec_id, file, packets, u64::MAX)?;
    assert_eq!(warnings, Vec::<String>::new());

    Ok((entry, given))
}

/// `read_with` of an MPEG-2 picture, whose file holds `packets` alone
fn read(packets: &[Vec<u8>]) -> Result<(TrackEntry, Vec<Given>), MuxError> {
    read_with(b"V_MPEG2", &packets.concat(), packets)
}

fn nanos(nanos: u64) -> Duration {
    Duration::from_nanos(nanos)
}

/// The times of `given`, in the order it was given
fn times(given: &[Given]) -> Vec<Duration> {
    given.iter().map(|given| given.time).collect()
}

/// The durations of `given`
fn durations(given: &[Given]) -> Vec<Option<Duration>> {
    given.iter().map(|given| given.lasts).collect()
}

/// The text of the failure of `read`
fn failure(read: Result<(TrackEntry, Vec<Given>), MuxError>) -> String {
    match read {
        Ok((_, given)) => panic!("read {} frames", given.len()),
        Err(error) => error.to_string(),
    }
}

/// At 60000/1001 frames a second a frame lasts 16683333.33 ns. The read
/// cuts each frame's length to 16683333 ns, and puts each frame where the
/// one before it ends, as mkvmerge times a bare stream. The fourth frame
/// lies at 50049999 ns, where three frames of the rate end at 50050000 ns.
/// mkvmerge writes a frame of 29.97 frames a second whose time is 500.5 ms
/// at 500 ms so [measured, mkvmerge v100]. The read gives an I or P frame
/// once the next one is decoded
#[test]
fn each_frame_lies_where_the_one_before_it_ends_its_length_cut_to_a_nanosecond() {
    let packets = [
        [
            mpeg2_sequence_header(MPEG_59_94, true),
            mpeg_group_of_pictures(true),
            mpeg2_picture(Mpeg2Picture::frame(0, MPEG_I_PICTURE)),
        ]
        .concat(),
        mpeg2_picture(Mpeg2Picture::frame(1, MPEG_P_PICTURE)),
        mpeg2_picture(Mpeg2Picture::frame(2, MPEG_P_PICTURE)),
        mpeg2_picture(Mpeg2Picture::frame(3, MPEG_P_PICTURE)),
    ];

    let (_, given) = read(&packets).unwrap();

    let expected = [0, 16_683_333, 33_366_666, 50_049_999].map(nanos);
    assert_eq!(times(&given), expected);
    assert_eq!(durations(&given), [Some(nanos(16_683_333)); 4]);
    let keyframes: Vec<bool> = given.iter().map(|given| given.keyframe).collect();
    assert_eq!(keyframes, [true, false, false, false]);
    let bytes: Vec<&[u8]> = given.iter().map(|given| &given.bytes[..]).collect();
    assert_eq!(bytes, packets.each_ref().map(|packet| &packet[..]));
}

/// In a progressive sequence a frame picture that repeats its first field
/// is shown for three frames where its top field comes first, and for two
/// otherwise (ISO/IEC 13818-2, 6.3.10). At 60000/1001 frames a second the
/// frames in the order they are decoded, I0 P3 B1 B2, last six fields
/// (50050000 ns), four (33366666), two (16683333) and six. Shown in the
/// order I0 B1 B2 P3, they start at 0, 50050000, 66733333 and 116783333
#[test]
fn a_frame_of_a_progressive_sequence_that_repeats_its_first_field_shows_two_or_three_frames() {
    let frame = |reference: u16, coding: u8| Mpeg2Picture::frame(reference, coding);
    let packets = [
        [
            mpeg2_sequence_header(MPEG_59_94, true),
            mpeg_group_of_pictures(true),
            mpeg2_picture(frame(0, MPEG_I_PICTURE).with_fields(true, true)),
        ]
        .concat(),
        mpeg2_picture(frame(3, MPEG_P_PICTURE).with_fields(false, true)),
        mpeg2_picture(frame(1, MPEG_B_PICTURE)),
        mpeg2_picture(frame(2, MPEG_B_PICTURE).with_fields(true, true)),
    ];

    let (_, given) = read(&packets).unwrap();

    let expected = [0, 116_783_333, 50_050_000, 66_733_333].map(nanos);
    assert_eq!(times(&given), expected);
    let expected = [50_050_000, 33_366_666, 16_683_333, 50_050_000].map(|n| Some(nanos(n)));
    assert_eq!(durations(&given), expected);
}

/// A stream of ISO/IEC 11172-2 has no extensions. Each frame lasts a
/// frame of the rate, and B pictures are shown when they are decoded
#[test]
fn an_mpeg1_stream_shows_each_frame_for_a_frame() {
    let packets = [
        [
            mpeg1_sequence_header(MPEG_25),
            mpeg1_picture(0, MPEG_I_PICTURE),
        ]
        .concat(),
        mpeg1_picture(3, MPEG_P_PICTURE),
        mpeg1_picture(1, MPEG_B_PICTURE),
        mpeg1_picture(2, MPEG_B_PICTURE),
    ];

    let (_, given) = read_with(b"V_MPEG1", &packets.concat(), &packets).unwrap();

    assert_eq!(times(&given), [0, 120, 40, 80].map(Duration::from_millis));
    assert_eq!(durations(&given), [Some(Duration::from_millis(40)); 4]);
}

/// ffmpeg ends a packet at a sequence end code, also between the two
/// fields of a frame [measured]. The read gives the frame of both packets
/// as one block, as mkvmerge writes it. A frame of two fields lasts a
/// frame
#[test]
fn the_two_fields_of_a_frame_in_two_packets_are_one_frame() {
    let first = [
        mpeg2_sequence_header(MPEG_25, false),
        mpeg_group_of_pictures(true),
        mpeg2_picture(Mpeg2Picture::field(0, MPEG_I_PICTURE, MPEG_TOP_FIELD)),
        MPEG_SEQUENCE_END.to_vec(),
    ]
    .concat();
    let second = mpeg2_picture(Mpeg2Picture::field(0, MPEG_P_PICTURE, MPEG_BOTTOM_FIELD));
    let packets = [first.clone(), second.clone()];

    let (_, given) = read(&packets).unwrap();

    assert_eq!(given.len(), 1);
    assert_eq!(given[0].bytes, [first, second].concat());
    assert_eq!(given[0].lasts, Some(Duration::from_millis(40)));
    assert!(given[0].keyframe);
}

/// The entry's CodecPrivate is the stream's first sequence header with its
/// extension, as mkvmerge writes it. The frame of a sequence header that
/// differs from the one before has the header as its CodecState, as
/// mkvmerge writes it [measured, mkvmerge v100]. Each frame lasts a frame
/// of the rate of its own sequence. The frames of a 25 Hz sequence end at
/// 80 ms, and those of a 50 Hz one follow there
#[test]
fn a_changed_sequence_header_is_the_codec_state_of_the_frame_it_starts() {
    let at_25 = mpeg2_sequence_header(MPEG_25, true);
    let at_50 = mpeg2_sequence_header(MPEG_50, true);
    let group = mpeg_group_of_pictures(true);
    let frame = |reference: u16, coding: u8| mpeg2_picture(Mpeg2Picture::frame(reference, coding));
    let packets = [
        [at_25.clone(), group.clone(), frame(0, MPEG_I_PICTURE)].concat(),
        frame(1, MPEG_P_PICTURE),
        [at_50.clone(), group, frame(0, MPEG_I_PICTURE)].concat(),
        frame(1, MPEG_P_PICTURE),
    ];

    let (entry, given) = read(&packets).unwrap();

    assert_eq!(entry.codec_private(), Some(&at_25[..]));
    assert_eq!(times(&given), [0, 40, 80, 100].map(Duration::from_millis));
    let expected = [40, 40, 20, 20].map(|ms| Some(Duration::from_millis(ms)));
    assert_eq!(durations(&given), expected);
    let states: Vec<Option<Vec<u8>>> = (given.iter())
        .map(|given| given.codec_state.clone())
        .collect();
    assert_eq!(states, [None, None, Some(at_50), None]);
}

/// The bytes ahead of the stream's first start code are no frame's.
/// mkvmerge leaves them out of the first block and of the CodecPrivate,
/// where ffmpeg keeps them [measured]
#[test]
fn the_bytes_ahead_of_the_first_start_code_are_left_out() {
    let sequence = mpeg2_sequence_header(MPEG_25, true);
    let first = [
        sequence.clone(),
        mpeg_group_of_pictures(true),
        mpeg2_picture(Mpeg2Picture::frame(0, MPEG_I_PICTURE)),
    ]
    .concat();
    let packets = [[&[0, 0, 0, 0, 0][..], &first].concat()];

    let (entry, given) = read(&packets).unwrap();

    assert_eq!(entry.codec_private(), Some(&sequence[..]));
    assert_eq!(given[0].bytes, first);
}

/// A frame is one frame picture, or a field of each parity of one
/// temporal_reference (ISO/IEC 13818-2, 6.3.9). A packet that holds
/// anything else fails the read by name, and so does a first field that the
/// next packet holds no pair of. mkvmerge pairs a field with the next field
/// of the other parity, whatever its temporal_reference [measured, mkvmerge
/// v100]
#[test]
fn a_field_picture_without_its_pair_fails_the_read() {
    let head = [
        mpeg2_sequence_header(MPEG_25, false),
        mpeg_group_of_pictures(true),
    ]
    .concat();
    let field = |reference: u16, structure: u8| {
        mpeg2_picture(Mpeg2Picture::field(reference, MPEG_I_PICTURE, structure))
    };
    let frame = mpeg2_picture(Mpeg2Picture::frame(1, MPEG_P_PICTURE));
    let unpaired = [
        // two fields of two frames
        vec![
            [
                head.clone(),
                field(0, MPEG_TOP_FIELD),
                field(1, MPEG_BOTTOM_FIELD),
            ]
            .concat(),
        ],
        // two top fields
        vec![
            [
                head.clone(),
                field(0, MPEG_TOP_FIELD),
                field(0, MPEG_TOP_FIELD),
            ]
            .concat(),
        ],
        // a field, then a frame
        vec![[head.clone(), field(0, MPEG_TOP_FIELD)].concat(), frame],
    ];
    for packets in unpaired {
        let failed = failure(read(&packets));
        assert!(
            failed.contains("a field picture without its pair"),
            "{failed}"
        );
    }
}

/// A stream that ends with the first field of a frame has that field left
/// out, and the read warns of it once. mkvmerge leaves it out [measured,
/// mkvmerge v100]. The frames ahead of it go out as they would without it:
/// the frame of temporal_reference 0 at 0, and the one of 1 at 40 ms, each
/// lasting a frame of 25 Hz
#[test]
fn a_field_that_the_stream_ends_with_is_left_out_with_a_warning() {
    let pair = |reference: u16, coding: u8| {
        let top = Mpeg2Picture::field(reference, coding, MPEG_TOP_FIELD);
        let bottom = Mpeg2Picture::field(reference, MPEG_P_PICTURE, MPEG_BOTTOM_FIELD);
        [mpeg2_picture(top), mpeg2_picture(bottom)].concat()
    };
    let lone = mpeg2_picture(Mpeg2Picture::field(2, MPEG_P_PICTURE, MPEG_TOP_FIELD));
    let packets = [
        [
            mpeg2_sequence_header(MPEG_25, false),
            mpeg_group_of_pictures(true),
            pair(0, MPEG_I_PICTURE),
        ]
        .concat(),
        pair(1, MPEG_P_PICTURE),
        lone,
    ];

    let (_, given, warnings) =
        read_held_to(b"V_MPEG2", &packets.concat(), &packets, u64::MAX).unwrap();

    assert_eq!(times(&given), [0, 40].map(Duration::from_millis));
    assert_eq!(durations(&given), [Some(Duration::from_millis(40)); 2]);
    let bytes: Vec<&[u8]> = given.iter().map(|given| &given.bytes[..]).collect();
    assert_eq!(bytes, [&packets[0][..], &packets[1][..]]);
    let warning = "track 1: the stream ends with one field of a frame, which is left out";
    assert_eq!(warnings, [warning]);
}

/// A picture header cut where its two bytes of temporal_reference and
/// picture_coding_type end, as a file cut inside the picture's headers
/// ends. No picture coding extension follows it
fn cut_inside_the_headers(reference: u16) -> Vec<u8> {
    let picture = mpeg2_picture(Mpeg2Picture::frame(reference, MPEG_P_PICTURE));

    picture[..6].to_vec()
}

/// A stream cut inside the headers of its last picture has that picture
/// left out, and the read warns of it once. mkvmerge leaves it out
/// [measured, mkvmerge v100]. The frames ahead of it go out as they would
/// without it: I0 at 0 and P1 at 40 ms, each lasting a frame of 25 Hz
#[test]
fn a_last_picture_cut_inside_its_headers_is_left_out_with_a_warning() {
    let frame = |reference: u16, coding: u8| mpeg2_picture(Mpeg2Picture::frame(reference, coding));
    let packets = [
        [
            mpeg2_sequence_header(MPEG_25, true),
            mpeg_group_of_pictures(true),
            frame(0, MPEG_I_PICTURE),
        ]
        .concat(),
        frame(1, MPEG_P_PICTURE),
        cut_inside_the_headers(2),
    ];

    let (_, given, warnings) =
        read_held_to(b"V_MPEG2", &packets.concat(), &packets, u64::MAX).unwrap();

    assert_eq!(times(&given), [0, 40].map(Duration::from_millis));
    assert_eq!(durations(&given), [Some(Duration::from_millis(40)); 2]);
    let bytes: Vec<&[u8]> = given.iter().map(|given| &given.bytes[..]).collect();
    assert_eq!(bytes, [&packets[0][..], &packets[1][..]]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

/// A picture without its coding extension that another packet follows is
/// not the stream's last. It fails the read by name, and the failure names
/// the packet that holds it. So does such a picture ahead of another in
/// the stream's last packet
#[test]
fn a_picture_without_its_coding_extension_ahead_of_the_streams_end_fails_the_read() {
    let frame = |reference: u16, coding: u8| mpeg2_picture(Mpeg2Picture::frame(reference, coding));
    let head = [
        mpeg2_sequence_header(MPEG_25, true),
        mpeg_group_of_pictures(true),
        frame(0, MPEG_I_PICTURE),
    ]
    .concat();
    let ahead_of_a_packet = [
        head.clone(),
        cut_inside_the_headers(1),
        frame(2, MPEG_P_PICTURE),
    ];
    let ahead_of_a_picture = [
        head,
        [cut_inside_the_headers(1), frame(2, MPEG_P_PICTURE)].concat(),
    ];

    for packets in [&ahead_of_a_packet[..], &ahead_of_a_picture] {
        let failed = failure(read(packets));

        let says =
            "packet 2 of ffmpeg's stream holds a picture of MPEG-2 without its coding extension";
        assert!(failed.contains(says), "{failed}");
    }
}

/// A sequence extension scales the rate of frame_rate_code by
/// frame_rate_extension_n + 1 over frame_rate_extension_d + 1 (ISO/IEC
/// 13818-2, 6.3.3). The code of 25 Hz with an n of 2 and a d of 4 is 15 Hz,
/// as ffmpeg writes a stream of 15 frames a second [measured]. A frame
/// lasts 66666666 ns, cut to the nanosecond, and each frame lies where the
/// one before it ends. mkvmerge reads no frame_rate_extension, and times
/// such a stream at 25 Hz [measured, mkvmerge v100]
#[test]
fn a_sequence_extension_scales_the_frame_rate_of_its_code() {
    let mut sequence = mpeg2_sequence_header(MPEG_25, true);
    // the extension's last byte: low_delay, two bits of
    // frame_rate_extension_n and five of frame_rate_extension_d
    *sequence.last_mut().unwrap() = 2 << 5 | 4;
    let frame = |reference: u16, coding: u8| mpeg2_picture(Mpeg2Picture::frame(reference, coding));
    let packets = [
        [
            sequence,
            mpeg_group_of_pictures(true),
            frame(0, MPEG_I_PICTURE),
        ]
        .concat(),
        frame(1, MPEG_P_PICTURE),
        frame(2, MPEG_P_PICTURE),
        frame(3, MPEG_P_PICTURE),
    ];

    let (_, given) = read(&packets).unwrap();

    let expected = [0, 66_666_666, 133_333_332, 199_999_998].map(nanos);
    assert_eq!(times(&given), expected);
    assert_eq!(durations(&given), [Some(nanos(66_666_666)); 4]);
}

/// temporal_reference counts the pictures of a group in ten bits, and so
/// goes back to 0 after 1023 (ISO/IEC 13818-2, 6.3.9). A group of 1,300
/// pictures in the order they are decoded, I0 then P3 B1 B2 P6 B4 B5 and
/// on, each of the temporal_reference of its place in the order shown,
/// modulo 1024. Each frame lies at its place in the order shown times 40
/// ms, so the times rise throughout, to 51.96 s. mkvmerge's times go back
/// where temporal_reference does [measured, mkvmerge v100]
#[test]
fn the_times_of_a_group_whose_temporal_reference_wraps_rise_throughout() {
    let mut shown_at = vec![0u64];
    for anchor in (3..1300).step_by(3) {
        shown_at.extend([anchor, anchor - 2, anchor - 1]);
    }
    assert_eq!(shown_at.len(), 1300);
    let frames = shown_at.iter().map(|shown| {
        let coding = match shown % 3 {
            0 if *shown == 0 => MPEG_I_PICTURE,
            0 => MPEG_P_PICTURE,
            _ => MPEG_B_PICTURE,
        };
        mpeg2_picture(Mpeg2Picture::frame((shown % 1024) as u16, coding))
    });
    let mut packets: Vec<Vec<u8>> = frames.collect();
    let head = [
        mpeg2_sequence_header(MPEG_25, true),
        mpeg_group_of_pictures(true),
    ];
    packets[0].splice(..0, head.concat());

    let (_, given) = read(&packets).unwrap();

    let expected: Vec<Duration> = (shown_at.iter())
        .map(|shown| Duration::from_millis(40 * shown))
        .collect();
    assert_eq!(times(&given), expected);
}

/// The frames of a stream whose I frame is followed by a P frame of
/// temporal_reference 9, eight B frames, and a P frame of 18. The first P
/// frame waits for the second, and each B frame waits behind it
fn a_run_of_eight_b_frames() -> Vec<Vec<u8>> {
    let frame = |reference: u16, coding: u8| mpeg2_picture(Mpeg2Picture::frame(reference, coding));
    let head = [
        mpeg2_sequence_header(MPEG_25, true),
        mpeg_group_of_pictures(true),
        frame(0, MPEG_I_PICTURE),
    ];
    let mut packets = vec![head.concat(), frame(9, MPEG_P_PICTURE)];
    packets.extend((1..9).map(|reference| frame(reference, MPEG_B_PICTURE)));
    packets.push(frame(18, MPEG_P_PICTURE));

    packets
}

/// The frames that wait behind an I or P frame for the next one count
/// toward the most bytes the read holds. A run of them that holds exactly
/// that most goes out whole. One byte less fails the read by name, at the
/// B frame that takes the run past it, and says how many bytes wait behind
/// which frame. A frame that has its time does not count: the I frame
/// ahead of the run, and the run itself once the P frame after it comes
#[test]
fn the_frames_that_wait_for_an_i_or_p_frame_are_held_to_the_most_the_read_holds() {
    let packets = a_run_of_eight_b_frames();
    let file = packets.concat();
    let run: usize = packets[1..10].iter().map(Vec::len).sum();

    let (_, given, _) = read_held_to(b"V_MPEG2", &file, &packets, run as u64).unwrap();
    assert_eq!(given.len(), 11);

    let most = run as u64 - 1;
    let failed = failure(
        read_held_to(b"V_MPEG2", &file, &packets, most).map(|(entry, given, _)| (entry, given)),
    );
    // the eight B frames behind the P frame of packet 2
    let behind: usize = packets[2..10].iter().map(Vec::len).sum();
    let expected = format!(
        "track 1: {behind} bytes of frames wait behind the frame of packet 2 of ffmpeg's \
         stream, which waits for the next I or P frame. The mux holds {most} bytes at the most"
    );
    assert_eq!(failed, expected);
}

/// The plan sends a bare stream to the read because its head holds a
/// sequence header ahead of its first picture. A head without one fails
/// the read by name: the file changed after the plan read it
#[test]
fn a_head_without_a_sequence_header_fails_the_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.m2v");
    let stream = [
        mpeg_group_of_pictures(true),
        mpeg2_picture(Mpeg2Picture::frame(0, MPEG_I_PICTURE)),
    ]
    .concat();
    std::fs::write(&path, &stream).unwrap();
    let mut entries = [entry_of(b"V_MPEG2")];
    let length = stream.len() as u64;

    let failed = PicturesTimedByHeaders::new(&mut entries, &["1"], true, &path, length);

    let failed = failed.map(|_| ()).unwrap_err().to_string();
    let expected = "track 1: the first 1048576 bytes of the source hold no sequence header ahead \
                    of a picture, where the plan read one";
    assert_eq!(failed, expected);
}

/// A packet of ffmpeg's stream that holds no picture, or more than a
/// frame, fails the read by name. So does a picture that no sequence
/// header lies ahead of, and a picture of MPEG-2 without its coding
/// extension (ISO/IEC 13818-2, 6.2.3.1) that the stream does not end with
#[test]
fn a_packet_that_holds_no_frame_fails_the_read() {
    let head = [
        mpeg2_sequence_header(MPEG_25, true),
        mpeg_group_of_pictures(true),
    ]
    .concat();
    let frame = |reference: u16| mpeg2_picture(Mpeg2Picture::frame(reference, MPEG_I_PICTURE));
    let cases = [
        (vec![head.clone(), MPEG_SEQUENCE_END.to_vec()], "no picture"),
        (
            vec![[head.clone(), frame(0), frame(1), frame(2)].concat()],
            "3 frame pictures",
        ),
        (
            vec![
                [head.clone(), mpeg1_picture(0, MPEG_I_PICTURE)].concat(),
                frame(1),
            ],
            "without its coding extension",
        ),
    ];
    for (packets, cause) in cases {
        let failed = failure(read(&packets));
        assert!(failed.contains(cause), "{failed}");
    }

    // a first packet without the sequence header that the file's head holds
    let file = [head.clone(), frame(0)].concat();
    let failed = failure(read_with(b"V_MPEG2", &file, &[frame(0)]));
    assert!(failed.contains("no sequence header ahead"), "{failed}");

    // a picture header cut short
    let cut = [head, frame(0)[..5].to_vec()].concat();
    let failed = failure(read(&[cut]));
    assert!(failed.contains("picture header"), "{failed}");
}

/// ffmpeg leaves out each picture ahead of a stream's first I picture
/// [measured]. The read fails where ffmpeg's packets do not hold every byte
/// of the file
#[test]
fn the_read_fails_where_ffmpegs_packets_hold_less_than_the_file() {
    let packets = [[
        mpeg2_sequence_header(MPEG_25, true),
        mpeg_group_of_pictures(true),
        mpeg2_picture(Mpeg2Picture::frame(0, MPEG_I_PICTURE)),
    ]
    .concat()];
    let left_out = mpeg2_picture(Mpeg2Picture::frame(0, MPEG_P_PICTURE));
    let file = [left_out, packets.concat()].concat();

    let failed = failure(read_with(b"V_MPEG2", &file, &packets));
    let counts = format!("{} of the source's {} bytes", packets[0].len(), file.len());
    assert!(failed.contains(&counts), "{failed}");
}

/// A track of another codec, and a file that is no bare stream, are not
/// timed by their headers
#[test]
fn only_a_bare_streams_mpeg_picture_is_timed_by_its_headers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.m2v");
    let stream = [
        mpeg2_sequence_header(MPEG_25, true),
        mpeg2_picture(Mpeg2Picture::frame(0, MPEG_I_PICTURE)),
    ]
    .concat();
    std::fs::write(&path, &stream).unwrap();
    let mut entries = [entry_of(b"V_MPEG2"), entry_of(b"V_MPEG4/ISO/AVC")];
    let (labels, length) = (["1", "2"], stream.len() as u64);

    let pictures = PicturesTimedByHeaders::new(&mut entries, &labels, true, &path, length);
    let pictures = pictures.unwrap();
    assert!(pictures.times(0));
    assert!(!pictures.times(1));

    let pictures = PicturesTimedByHeaders::new(&mut entries, &labels, false, &path, length);
    assert!(!pictures.unwrap().times(0));
}
