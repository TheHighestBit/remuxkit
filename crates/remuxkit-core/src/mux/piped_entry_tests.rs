//! The parts of a piped track's entry that the output states as mkvmerge
//! writes them: held against the specifications of the fields and of the
//! headers they are read from

use std::time::Duration;

use muxkit::ebml::{children, read_uint, write_element, write_uint};
use muxkit::{TrackEntry, id};

use super::piped_entry::as_the_output_takes_it;

/// An entry of `codec_id` as ffmpeg writes one, with `codec_private`, a
/// DefaultDuration of `default_duration` and a Video master of `video`
fn entry_of_ffmpeg(
    codec_id: &str,
    codec_private: Option<&[u8]>,
    default_duration: Option<Duration>,
    video: Option<&[(id::Id, u64)]>,
) -> TrackEntry {
    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_UID, 1);
    write_element(&mut data, id::CODEC_ID, codec_id.as_bytes());
    let track_type = if codec_id.starts_with("V_") { 1 } else { 2 };
    write_uint(&mut data, id::TRACK_TYPE, track_type);
    if let Some(codec_private) = codec_private {
        write_element(&mut data, id::CODEC_PRIVATE, codec_private);
    }
    if let Some(duration) = default_duration {
        write_uint(&mut data, id::DEFAULT_DURATION, duration.as_nanos() as u64);
    }
    if let Some(fields) = video {
        let mut master = Vec::new();
        for (id, value) in fields {
            write_uint(&mut master, *id, *value);
        }
        write_element(&mut data, id::VIDEO, &master);
    }

    TrackEntry::from_source(&data).unwrap()
}

/// An MPEG-2 sequence header of 64 by 48 pixels at `frame_rate_code`,
/// followed by a sequence extension of `extension`, its
/// frame_rate_extension_n and frame_rate_extension_d (ISO/IEC 13818-2,
/// 6.2.2.1 and 6.2.2.3)
fn sequence_header(frame_rate_code: u8, extension: Option<(u8, u8)>) -> Vec<u8> {
    // twelve bits of width and of height, the aspect ratio of square
    // pixels and the rate, then the bit rate, a marker, the size of the
    // buffer and three flags, without matrices
    let mut header = vec![0, 0, 1, 0xB3, 0x04, 0x00, 0x30, 0x10 | frame_rate_code];
    header.extend([0xFF, 0xFF, 0xE0, 0x18]);
    if let Some((n, d)) = extension {
        // the identifier 1, Main profile at Main level, a sequence that is
        // not progressive, 4:2:0, no extension of the size, the bit rate or
        // the buffer, and a marker. low_delay is 0
        header.extend([0, 0, 1, 0xB5, 0x14, 0x82, 0x00, 0x01, 0x00]);
        header.push(n << 5 | d);
    }

    header
}

/// The DefaultDuration that the output takes of an entry of `codec_id`
/// with `codec_private`, for which ffmpeg stated 40 ms
fn default_duration_taken(codec_id: &str, codec_private: Option<&[u8]>) -> Option<Duration> {
    let forty = Some(Duration::from_millis(40));
    let written = entry_of_ffmpeg(codec_id, codec_private, forty, None);

    as_the_output_takes_it(&written).unwrap().default_duration()
}

/// The frame_rate_code of a sequence header names a rate of table 6-4 of
/// ISO/IEC 13818-2. The DefaultDuration is a frame of it, cut to the
/// nanosecond, as mkvmerge writes it [measured, mkvmerge v100: 33366666 ns
/// at 30000/1001 and 41708333 ns at 24000/1001]
#[test]
fn an_mpeg2_pictures_default_duration_is_a_frame_of_its_sequence_headers_rate() {
    let nanos = [
        (1, 41_708_333),
        (2, 41_666_666),
        (3, 40_000_000),
        (4, 33_366_666),
        (5, 33_333_333),
        (6, 20_000_000),
        (7, 16_683_333),
        (8, 16_666_666),
    ];
    for (code, nanos) in nanos {
        let header = sequence_header(code, None);
        let taken = default_duration_taken("V_MPEG2", Some(&header));
        assert_eq!(taken, Some(Duration::from_nanos(nanos)), "{code}");
    }

    // MPEG-1's sequence header names its rate in the same four bits
    // (ISO/IEC 11172-2, 2.4.3.2)
    let header = sequence_header(6, None);
    let mpeg1 = default_duration_taken("V_MPEG1", Some(&header));
    assert_eq!(mpeg1, Some(Duration::from_millis(20)));
}

/// A sequence extension scales the rate by frame_rate_extension_n + 1 over
/// frame_rate_extension_d + 1 (ISO/IEC 13818-2, 6.3.5)
#[test]
fn a_sequence_extension_scales_the_rate_of_the_default_duration() {
    let doubled = sequence_header(3, Some((1, 0)));
    let taken = default_duration_taken("V_MPEG2", Some(&doubled));
    assert_eq!(taken, Some(Duration::from_millis(20)));

    // 30 frames a second over 2 is 15
    let halved = sequence_header(5, Some((0, 1)));
    let taken = default_duration_taken("V_MPEG2", Some(&halved));
    assert_eq!(taken, Some(Duration::from_nanos(66_666_666)));

    let plain = sequence_header(5, Some((0, 0)));
    let taken = default_duration_taken("V_MPEG2", Some(&plain));
    assert_eq!(taken, Some(Duration::from_nanos(33_333_333)));
}

/// An extension names what it holds by its extension_start_code_identifier
/// (ISO/IEC 13818-2, table 6-2). A sequence display extension, identifier
/// 2, holds no frame_rate_extension, whatever its bytes
#[test]
fn an_extension_of_another_kind_does_not_scale_the_rate() {
    let mut header = sequence_header(5, None);
    // the identifier 2, a video format and no colour description, then
    // bytes of the display size
    header.extend([0, 0, 1, 0xB5, 0x20, 0x00, 0x00, 0x00, 0x00, 0x3F]);

    let taken = default_duration_taken("V_MPEG2", Some(&header));

    assert_eq!(taken, Some(Duration::from_nanos(33_333_333)));
}

/// An entry without a sequence header, or with a frame_rate_code that table
/// 6-4 reserves, keeps the DefaultDuration ffmpeg stated. So does a picture
/// of another codec
#[test]
fn a_picture_without_a_rate_in_its_sequence_header_keeps_ffmpegs_default_duration() {
    let forty = Some(Duration::from_millis(40));
    assert_eq!(default_duration_taken("V_MPEG2", None), forty);
    for reserved in [0, 9, 15] {
        let header = sequence_header(reserved, None);
        assert_eq!(default_duration_taken("V_MPEG2", Some(&header)), forty);
    }

    let header = sequence_header(4, None);
    let of_mpeg4 = default_duration_taken("V_MPEG4/ISO/ASP", Some(&header));
    assert_eq!(of_mpeg4, forty);
}

/// The Matroska codec mapping names no CodecPrivate for MPEG audio, and
/// mkvmerge writes none. ffmpeg writes the 12 bytes an AVI file's MP3 format
/// block has after its WAVEFORMATEX [measured]. Other audio keeps its
/// CodecPrivate
#[test]
fn mpeg_audio_states_no_codec_private() {
    let format_block = [1, 0, 2, 0, 0, 0, 0x22, 1, 1, 0, 0x71, 5];
    for codec_id in ["A_MPEG/L1", "A_MPEG/L2", "A_MPEG/L3"] {
        let written = entry_of_ffmpeg(codec_id, Some(&format_block), None, None);
        let taken = as_the_output_takes_it(&written).unwrap();
        assert_eq!(taken.codec_private(), None, "{codec_id}");
        assert_eq!(taken.child(id::CODEC_ID), Some(codec_id.as_bytes()));
    }

    let config = [0x12, 0x08];
    let aac = entry_of_ffmpeg("A_AAC", Some(&config), None, None);
    let taken = as_the_output_takes_it(&aac).unwrap();
    assert_eq!(taken.codec_private(), Some(&config[..]));
}

/// The fields of the Video master that the output takes of a picture entry
/// whose Video master holds `fields`, each with its value
fn video_taken(fields: &[(id::Id, u64)]) -> Vec<(id::Id, u64)> {
    let written = entry_of_ffmpeg("V_MS/VFW/FOURCC", None, None, Some(fields));
    let taken = as_the_output_takes_it(&written).unwrap();
    let video = children(taken.child(id::VIDEO).unwrap()).unwrap();

    (video.iter())
        .map(|field| (field.header.id, read_uint(field.data).unwrap()))
        .collect()
}

/// A DisplayUnit of 4 says the display size is not known (RFC 9559,
/// 5.1.4.1.28.14). ffmpeg writes one where the file does not state the
/// shape of its pixels, and no display size. mkvmerge writes no display
/// size, which a reader takes to be the picture's size (5.1.4.1.28.10). A
/// display size that is stated, and a DisplayUnit of another kind, stay
#[test]
fn a_display_unit_that_says_the_size_is_not_known_is_left_out() {
    let pixels = [(id::PIXEL_WIDTH, 176), (id::PIXEL_HEIGHT, 144)];
    let unknown = [&pixels[..], &[(id::DISPLAY_UNIT, 4)]].concat();
    assert_eq!(video_taken(&unknown), pixels);

    let sized = [
        &pixels[..],
        &[(id::DISPLAY_WIDTH, 4), (id::DISPLAY_HEIGHT, 3)],
        &[(id::DISPLAY_UNIT, 4)],
    ]
    .concat();
    assert_eq!(video_taken(&sized), sized);

    let in_centimetres = [&pixels[..], &[(id::DISPLAY_UNIT, 1)]].concat();
    assert_eq!(video_taken(&in_centimetres), in_centimetres);
}
