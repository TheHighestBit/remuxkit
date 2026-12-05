//! What the probe reads of an AVI file's head: what its header list states
//! of each stream (the AVI RIFF file reference, Microsoft), and what each
//! stream of H.264 says up to its first picture, in the codec's header that
//! its stream format holds and in its first chunks (ITU-T H.264, 7.3.2.1.1
//! and 7.3.3)

use std::path::{Path, PathBuf};

use super::read_avi_streams;
use crate::dovi::NalBuf;
use crate::probe::{AviH264Start, AviStreamFacts};
use crate::testing::{
    AviChunk, AviHead, AviStream, H264_I_SLICE, H264OrderCount, H264Slice, H264Sps, annex_b, avi,
    avi_with, bitmap_info_header, h264_pps, riff_chunk,
};

/// The bytes of a BITMAPINFOHEADER
const BITMAPINFOHEADER: u32 = 40;

/// A WAVEFORMATEX of AC-3 at 48 kHz, of one channel: 18 bytes
fn ac3_format() -> Vec<u8> {
    let mut format = 0x2000u16.to_le_bytes().to_vec();
    format.extend(1u16.to_le_bytes());
    format.extend(48_000u32.to_le_bytes());
    format.extend(8000u32.to_le_bytes());
    format.extend(256u16.to_le_bytes());
    format.extend([0; 4]);

    format
}

/// A picture at 25 frames a second under the code `code`, whose stream
/// format holds `extra` behind its BITMAPINFOHEADER, of `chunks`
fn picture(code: [u8; 4], extra: &[u8], chunks: Vec<Vec<u8>>) -> AviStream {
    AviStream {
        kind: *b"vids",
        handler: code,
        scale: 1,
        rate: 25,
        start: 0,
        sample_size: 0,
        format: bitmap_info_header(64, 48, code, extra),
        chunks: (chunks.into_iter())
            .map(|bytes| AviChunk {
                bytes,
                keyframe: true,
            })
            .collect(),
    }
}

/// Sound of AC-3 at 48 kHz, of `chunks` chunks of 256 bytes
fn sound(chunks: usize) -> AviStream {
    AviStream {
        kind: *b"auds",
        handler: [0; 4],
        scale: 1536,
        rate: 48_000,
        start: 0,
        sample_size: 0,
        format: ac3_format(),
        chunks: vec![
            AviChunk {
                bytes: vec![0x0B; 256],
                keyframe: true,
            };
            chunks
        ],
    }
}

/// The file `bytes`, written as `name` in `dir`
fn written(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();

    path
}

/// An SPS of `sps`, a PPS that names it, and a slice of an IDR picture of
/// both: the first chunk of a stream
fn idr_chunk(sps: &H264Sps, slice: H264Slice) -> Vec<u8> {
    let units: [NalBuf; 3] = [sps.nal(), h264_pps(0, 0, false), slice.nal(sps, false)];
    let units: Vec<&[u8]> = units.iter().map(Vec::as_slice).collect();

    annex_b(&units)
}

/// The slice of an I picture of IDR picture 0, of a frame
fn idr_frame() -> H264Slice {
    H264Slice {
        idr: Some(0),
        slice_type: H264_I_SLICE,
        ..H264Slice::default()
    }
}

/// The facts of a picture stream of H.264 at 25 frames a second whose
/// stream format holds a BITMAPINFOHEADER and `extra`
fn h264_facts(extra: &[u8], h264: AviH264Start) -> AviStreamFacts {
    AviStreamFacts {
        picture: true,
        frame_rate: true,
        format_bytes: BITMAPINFOHEADER + extra.len() as u32,
        h264: Some(h264),
    }
}

/// What the header list states of each stream, in the order of its stream
/// lists: whether the stream is a picture, whether it has a frame rate, and
/// the bytes of its format. A stream that states no rate takes the main
/// header's frame period, as ffmpeg times it. Neither a picture nor sound
/// is read for H.264 that ffprobe does not name
#[test]
fn the_header_lists_streams_are_read_with_their_kind_rate_and_format() {
    let dir = tempfile::tempdir().unwrap();
    let extra = [0, 0, 1, 0xB0];
    let streams = [picture(*b"XVID", &extra, vec![vec![1; 8]; 3]), sound(3)];
    let path = written(dir.path(), "in.avi", &avi(&streams, true));

    let facts = read_avi_streams(&path, &[]).unwrap();

    let expected = [
        AviStreamFacts {
            picture: true,
            frame_rate: true,
            format_bytes: 44,
            h264: None,
        },
        AviStreamFacts {
            picture: false,
            frame_rate: true,
            format_bytes: 18,
            h264: None,
        },
    ];
    assert_eq!(facts, expected);

    for (frame_period, frame_rate) in [(40_000, true), (0, false)] {
        let unrated = AviStream {
            scale: 0,
            rate: 0,
            ..picture(*b"XVID", &extra, vec![vec![1; 8]; 3])
        };
        let head = AviHead {
            frame_period: Some(frame_period),
            ..AviHead::default()
        };
        let path = written(
            dir.path(),
            "unrated.avi",
            &avi_with(&[unrated], true, &head),
        );

        let facts = read_avi_streams(&path, &[]).unwrap();

        assert_eq!(facts[0].frame_rate, frame_rate, "{frame_period}");
    }
}

/// A picture's format of 30 bytes is shorter than a BITMAPINFOHEADER, and
/// the probe gives its length. A stream list of padding numbers no stream.
/// A stream list that runs past the header list's end ends the list, and
/// its stream is not read
#[test]
fn a_short_format_padding_and_a_stream_list_past_the_list_are_read_as_the_mux_reads_them() {
    let dir = tempfile::tempdir().unwrap();
    let mut short = picture(*b"XVID", &[], vec![vec![1; 8]; 3]);
    short.format.truncate(30);
    let head = AviHead {
        padding_stream: true,
        ..AviHead::default()
    };
    let path = written(dir.path(), "short.avi", &avi_with(&[short], true, &head));

    let facts = read_avi_streams(&path, &[]).unwrap();

    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0].format_bytes, 30);

    let head = AviHead {
        last_stream_list_overstates: 4,
        ..AviHead::default()
    };
    let streams = [picture(*b"XVID", &[], vec![vec![1; 8]; 3]), sound(3)];
    let path = written(dir.path(), "past.avi", &avi_with(&streams, true, &head));

    assert_eq!(read_avi_streams(&path, &[]).unwrap().len(), 1);
}

/// A file that is no RIFF form of AVI, and one whose stream list holds no
/// stream format, have no header that reads
#[test]
fn a_header_list_that_does_not_read_gives_no_streams() {
    let dir = tempfile::tempdir().unwrap();
    let mut wave = avi(&[sound(2)], true);
    wave[8..12].copy_from_slice(b"WAVE");
    let path = written(dir.path(), "wave.avi", &wave);
    assert_eq!(read_avi_streams(&path, &[]), None);

    // a stream list of its header alone, `strh` of 56 bytes of a picture
    let mut header = b"vidsXVID".to_vec();
    header.resize(56, 0);
    let stream_list = riff_chunk(
        b"LIST",
        &[&b"strl"[..], &riff_chunk(b"strh", &header)].concat(),
    );
    let main = riff_chunk(b"avih", &[0; 56]);
    let header_list = riff_chunk(b"LIST", &[&b"hdrl"[..], &main, &stream_list].concat());
    let movi = riff_chunk(b"LIST", b"movi");
    let file = riff_chunk(b"RIFF", &[&b"AVI "[..], &header_list, &movi].concat());
    let path = written(dir.path(), "no-format.avi", &file);

    assert_eq!(read_avi_streams(&path, &[0]), None);
}

/// The first SPS's pic_order_cnt_type is read from the stream's first
/// chunk, of each type. The first picture's slice codes a frame, also where
/// the SPS allows fields and the picture is a frame of macroblock pairs
#[test]
fn the_first_sps_and_the_first_pictures_field_flag_are_read_from_the_first_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let orders = [
        (H264OrderCount::Zero { lsb_bits_minus4: 4 }, 0),
        (H264OrderCount::One, 1),
        (H264OrderCount::Two, 2),
    ];
    for frames_alone in [true, false] {
        for (order_count, pic_order_cnt_type) in orders {
            let sps = H264Sps {
                order_count,
                frames_alone,
                ..H264Sps::default()
            };
            let chunk = idr_chunk(&sps, idr_frame());
            let streams = [picture(*b"H264", &[], vec![chunk; 3])];
            let path = written(dir.path(), "in.avi", &avi(&streams, true));

            let facts = read_avi_streams(&path, &[0]).unwrap();

            let start = AviH264Start {
                pic_order_cnt_type: Some(pic_order_cnt_type),
                first_picture_a_field: false,
            };
            assert_eq!(facts, [h264_facts(&[], start)], "{pic_order_cnt_type}");
        }
    }
}

/// A slice whose field_pic_flag is set codes a field: the top field and the
/// bottom field alike
#[test]
fn a_first_picture_coded_as_a_field_is_read_as_a_field() {
    let dir = tempfile::tempdir().unwrap();
    let sps = H264Sps {
        frames_alone: false,
        ..H264Sps::default()
    };
    for bottom in [false, true] {
        let field = H264Slice {
            field: Some(bottom),
            ..idr_frame()
        };
        let chunk = idr_chunk(&sps, field);
        let streams = [picture(*b"H264", &[], vec![chunk; 2])];
        let path = written(dir.path(), "in.avi", &avi(&streams, true));

        let facts = read_avi_streams(&path, &[0]).unwrap();

        let start = AviH264Start {
            pic_order_cnt_type: Some(0),
            first_picture_a_field: true,
        };
        assert_eq!(facts, [h264_facts(&[], start)], "{bottom}");
    }
}

/// ffmpeg takes the codec's header behind the BITMAPINFOHEADER as the
/// stream's sets (`libavformat/avidec.c`). Its SPS is the stream's first,
/// ahead of the chunks': as units of an Annex B stream, and as an
/// AVCDecoderConfigurationRecord whose units the chunks hold behind lengths
/// of four bytes (ISO/IEC 14496-15, 5.3.3.1)
#[test]
fn the_sets_of_the_stream_format_come_ahead_of_the_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let of_type = |order_count| H264Sps {
        order_count,
        ..H264Sps::default()
    };
    let type_1 = of_type(H264OrderCount::One);
    let type_0 = of_type(H264OrderCount::Zero { lsb_bits_minus4: 4 });

    let ahead = annex_b(&[&type_1.nal(), &h264_pps(0, 0, false)]);
    let chunk = idr_chunk(&type_0, idr_frame());
    let streams = [picture(*b"H264", &ahead, vec![chunk; 2])];
    let path = written(dir.path(), "annex-b.avi", &avi(&streams, true));
    let facts = read_avi_streams(&path, &[0]).unwrap();
    let start = AviH264Start {
        pic_order_cnt_type: Some(1),
        first_picture_a_field: false,
    };
    assert_eq!(facts, [h264_facts(&ahead, start)]);

    // configurationVersion 1, the profile, its compatibility and level,
    // lengthSizeMinusOne of 3, one SPS and one PPS, each behind its length
    let type_2 = of_type(H264OrderCount::Two);
    let (sps, pps) = (type_2.nal(), h264_pps(0, 0, false));
    let mut record = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
    record.extend((sps.len() as u16).to_be_bytes());
    record.extend(&sps);
    record.push(1);
    record.extend((pps.len() as u16).to_be_bytes());
    record.extend(&pps);
    let slice = idr_frame().nal(&type_2, false);
    let chunk = [&(slice.len() as u32).to_be_bytes()[..], &slice].concat();
    let streams = [picture(*b"avc1", &record, vec![chunk; 2])];
    let path = written(dir.path(), "record.avi", &avi(&streams, true));
    let facts = read_avi_streams(&path, &[0]).unwrap();
    let start = AviH264Start {
        pic_order_cnt_type: Some(2),
        first_picture_a_field: false,
    };
    assert_eq!(facts, [h264_facts(&record, start)]);
}

/// A stream cut ahead of its first keyframe starts with slices that name
/// sets the stream has not given. Such a picture is passed over, and the
/// first picture is the first one whose sets came
#[test]
fn a_picture_ahead_of_the_streams_sets_is_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    let sps = H264Sps {
        frames_alone: false,
        ..H264Sps::default()
    };
    let frame = H264Slice {
        frame_num: 1,
        ..H264Slice::default()
    };
    let unready = annex_b(&[&frame.nal(&sps, false)]);
    let field = H264Slice {
        field: Some(false),
        ..idr_frame()
    };
    let chunks = vec![unready, idr_chunk(&sps, field)];
    let streams = [picture(*b"H264", &[], chunks)];
    let path = written(dir.path(), "in.avi", &avi(&streams, true));

    let facts = read_avi_streams(&path, &[0]).unwrap();

    let start = AviH264Start {
        pic_order_cnt_type: Some(0),
        first_picture_a_field: true,
    };
    assert_eq!(facts, [h264_facts(&[], start)]);
}

/// The walk to the first picture passes over the chunks of other streams,
/// and reads the chunks of a list of chunks, `rec `, as the frames' list's
/// own. The picture's stream is the second, so its chunks are `01dc`
#[test]
fn the_walk_passes_over_sound_and_into_lists_of_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let sps = H264Sps {
        frames_alone: false,
        order_count: H264OrderCount::Two,
        ..H264Sps::default()
    };
    let field = H264Slice {
        field: Some(true),
        ..idr_frame()
    };
    let streams = [sound(1), picture(*b"H264", &[], vec![])];
    let file = avi(&streams, false);
    // the file up to its frames' list, which holds the sound's one chunk
    let movi = file.windows(4).position(|code| code == b"movi").unwrap();
    let mut head = file[..movi - 8].to_vec();
    let sound_chunks = riff_chunk(b"00wb", &[0x0B; 256]).repeat(3);
    let record = riff_chunk(b"01dc", &idr_chunk(&sps, field));
    let rec = riff_chunk(b"LIST", &[&b"rec "[..], &sound_chunks, &record].concat());
    head.extend(riff_chunk(
        b"LIST",
        &[&b"movi"[..], &sound_chunks, &rec].concat(),
    ));
    let size = (head.len() - 8) as u32;
    head[4..8].copy_from_slice(&size.to_le_bytes());
    let path = written(dir.path(), "in.avi", &head);

    let facts = read_avi_streams(&path, &[1]).unwrap();

    let start = AviH264Start {
        pic_order_cnt_type: Some(2),
        first_picture_a_field: true,
    };
    assert_eq!(facts[1], h264_facts(&[], start));
}

/// A chunk of an uncompressed picture, `NNdb`, is a picture's chunk as a
/// compressed picture's chunk, `NNdc`, is one (the AVI RIFF file
/// reference). The walk reads the first picture of a stream whose chunks
/// are named so: here a field. The frames' list holds the stream's two
/// chunks, and the index names them again
#[test]
fn a_chunk_of_an_uncompressed_picture_is_walked_as_a_pictures_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let sps = H264Sps {
        frames_alone: false,
        ..H264Sps::default()
    };
    let field = H264Slice {
        field: Some(true),
        ..idr_frame()
    };
    let streams = [picture(*b"H264", &[], vec![idr_chunk(&sps, field); 2])];
    let mut file = avi(&streams, true);
    let codes: Vec<usize> = (file.windows(4).enumerate())
        .filter(|(_, code)| *code == b"00dc")
        .map(|(at, _)| at)
        .collect();
    assert_eq!(codes.len(), 4);
    for at in codes {
        file[at..at + 4].copy_from_slice(b"00db");
    }
    let path = written(dir.path(), "in.avi", &file);

    let facts = read_avi_streams(&path, &[0]).unwrap();

    let start = AviH264Start {
        pic_order_cnt_type: Some(0),
        first_picture_a_field: true,
    };
    assert_eq!(facts, [h264_facts(&[], start)]);
}

/// A stream whose chunks hold no picture has an SPS, where one came, and
/// no first picture coded as a field. Nor does a stream of no chunk
#[test]
fn a_stream_without_a_picture_has_no_first_field() {
    let dir = tempfile::tempdir().unwrap();
    let sps = H264Sps::default();
    let sets = annex_b(&[&sps.nal(), &h264_pps(0, 0, false)]);
    let streams = [picture(*b"H264", &[], vec![sets; 3])];
    let path = written(dir.path(), "sets.avi", &avi(&streams, true));

    let facts = read_avi_streams(&path, &[0]).unwrap();

    let start = AviH264Start {
        pic_order_cnt_type: Some(0),
        first_picture_a_field: false,
    };
    assert_eq!(facts, [h264_facts(&[], start)]);

    let streams = [picture(*b"H264", &[], vec![])];
    let path = written(dir.path(), "empty.avi", &avi(&streams, true));
    let facts = read_avi_streams(&path, &[0]).unwrap();
    let start = AviH264Start {
        pic_order_cnt_type: None,
        first_picture_a_field: false,
    };
    assert_eq!(facts, [h264_facts(&[], start)]);
}
