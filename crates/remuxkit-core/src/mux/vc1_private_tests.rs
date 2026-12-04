//! The CodecPrivate of a piped VC-1 track, held against the form mkvmerge
//! writes: a BITMAPINFOHEADER, a byte of 0, the sequence header and the
//! first entry point after it (`src/output/p_vc1.cpp`)

use muxkit::ebml::{write_element, write_uint};
use muxkit::{TrackEntry, id};

use super::piped_decode_times_tests::vc1_and_ac3;
use super::piped_tests::piped_job;
use super::tests::{output, run};
use super::vc1_private::restate_the_vc1_codec_private;
use crate::testing::{vc1_entry_point, vc1_sequence_header};

/// A BITMAPINFOHEADER of `fourcc` and of `width` by `height`, which counts
/// itself alone and states no resolution, as ffmpeg writes one
/// (`ff_put_bmp_header`, `libavformat/riffenc.c`)
fn ffmpeg_header(fourcc: &[u8; 4], width: u32, height: u32) -> Vec<u8> {
    let fields: [&[u8]; 7] = [
        &40u32.to_le_bytes(),
        &width.to_le_bytes(),
        &height.to_le_bytes(),
        &1u16.to_le_bytes(),
        &24u16.to_le_bytes(),
        fourcc,
        &(width * height * 3).to_le_bytes(),
    ];

    [&fields.concat()[..], &[0; 16]].concat()
}

/// The CodecPrivate mkvmerge writes of a picture of `width` by `height`
/// with `headers`, its sequence header and entry point: biSize counts it
/// all, the resolutions are 1 pixel a metre, and a byte of 0 stands ahead
/// of the headers
fn as_mkvmerge_writes_it(width: u32, height: u32, headers: &[u8]) -> Vec<u8> {
    let size = 40 + 1 + headers.len() as u32;
    let fields: [&[u8]; 11] = [
        &size.to_le_bytes(),
        &width.to_le_bytes(),
        &height.to_le_bytes(),
        &1u16.to_le_bytes(),
        &24u16.to_le_bytes(),
        b"WVC1",
        &(width * height * 3).to_le_bytes(),
        &1u32.to_le_bytes(),
        &1u32.to_le_bytes(),
        &[0; 8],
        &[0],
    ];

    [&fields.concat()[..], headers].concat()
}

/// An entry of `codec_id` with `private` as its CodecPrivate
fn entry_with(codec_id: &str, private: &[u8]) -> TrackEntry {
    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_TYPE, 1);
    write_element(&mut data, id::CODEC_ID, codec_id.as_bytes());
    write_element(&mut data, id::CODEC_PRIVATE, private);

    TrackEntry::from_source(&data).unwrap()
}

/// A stream may state a second entry point ahead of its first frame. ffmpeg
/// keeps each in its CodecPrivate, and mkvmerge the first [measured]. A
/// zero byte ahead of a start code is no part of the unit before it, since
/// a unit ends with the 1 of its flushing bits (SMPTE 421M, annex E). The
/// size is the largest coded size of the sequence header, 1280 by 720,
/// whatever size ffmpeg's header states
#[test]
fn a_vc1_codec_private_is_restated_with_the_sequence_header_and_the_first_entry_point() {
    let header = vc1_sequence_header(1280, 720);
    let first = vc1_entry_point();
    // the same entry point, with CLOSED_ENTRY cleared
    let mut second = first.clone();
    second[4] &= !0x40;
    let ffmpegs = [
        ffmpeg_header(b"WVC1", 1920, 1080),
        header.clone(),
        vec![0],
        first.clone(),
        vec![0],
        second,
    ]
    .concat();
    let mut entry = entry_with("V_MS/VFW/FOURCC", &ffmpegs);

    restate_the_vc1_codec_private(&mut entry);

    let headers = [header, first].concat();
    assert_eq!(
        entry.codec_private(),
        Some(&as_mkvmerge_writes_it(1280, 720, &headers)[..])
    );
}

/// A sequence header of 2 by 2 pixels holds three zero bytes, and so an
/// emulation prevention byte ahead of the third (SMPTE 421M, annex E). The
/// size is read past it
#[test]
fn the_size_of_a_vc1_sequence_header_is_read_past_an_emulation_prevention_byte() {
    let header = vc1_sequence_header(2, 2);
    assert_eq!(header[4..8], [0xCA, 0, 0, 3]);
    let ffmpegs = [
        ffmpeg_header(b"WVC1", 2, 2),
        header.clone(),
        vc1_entry_point(),
    ]
    .concat();
    let mut entry = entry_with("V_MS/VFW/FOURCC", &ffmpegs);

    restate_the_vc1_codec_private(&mut entry);

    let headers = [header, vc1_entry_point()].concat();
    let expected = as_mkvmerge_writes_it(2, 2, &headers);
    assert_eq!(entry.codec_private(), Some(&expected[..]));
}

/// A BITMAPINFOHEADER of another FourCC, and a CodecPrivate of another
/// CodecID, stay as ffmpeg wrote them
#[test]
fn a_codec_private_that_is_not_of_vc1_is_left_as_it_is() {
    let headers = [vc1_sequence_header(64, 48), vc1_entry_point()].concat();
    for (codec_id, fourcc) in [("V_MS/VFW/FOURCC", b"FLV1"), ("V_MPEG2", b"WVC1")] {
        let private = [ffmpeg_header(fourcc, 64, 48), headers.clone()].concat();
        let mut entry = entry_with(codec_id, &private);

        restate_the_vc1_codec_private(&mut entry);

        assert_eq!(entry.codec_private(), Some(&private[..]), "{codec_id}");
    }
}

/// ffmpeg's pipe gives the VC-1 track of a transport stream its sequence
/// header and entry point behind a BITMAPINFOHEADER. The output's entry
/// holds them as mkvmerge writes them
#[test]
fn a_piped_vc1_tracks_codec_private_is_as_mkvmerge_writes_it() {
    let dir = tempfile::tempdir().unwrap();
    let (path, ..) = vc1_and_ac3(dir.path(), 0);
    let job = piped_job(path, -10_040_000_000, &[0]);

    run(&job).unwrap();

    let out = output(&job);
    let headers = [vc1_sequence_header(64, 48), vc1_entry_point()].concat();
    let expected = as_mkvmerge_writes_it(64, 48, &headers);
    assert_eq!(out.tracks()[0].codec_private(), Some(&expected[..]));
}
