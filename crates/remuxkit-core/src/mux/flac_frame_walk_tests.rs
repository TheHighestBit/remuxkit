//! The length of a FLAC frame as its header and its subframes code it (RFC
//! 9639, 9), held against the packets ffprobe gives of files that the
//! bundle's encoder writes, and against frames written by hand

use std::path::Path;

use h264_reader::rbsp::{BitWrite, BitWriter};

use super::flac_frame_walk::flac_frame_length;
use crate::testing::{ffmpeg_to_file, ffprobe, run_tool};

/// The bytes of a FLAC file after its marker and its metadata blocks: its
/// frames (RFC 9639, 8.1)
fn frames_of_file(file: &[u8]) -> &[u8] {
    let mut at = 4;
    loop {
        let length = u32::from_be_bytes([0, file[at + 1], file[at + 2], file[at + 3]]);
        let last = file[at] & 0x80 != 0;
        at += 4 + length as usize;
        if last {
            return &file[at..];
        }
    }
}

/// The sizes of the packets ffprobe gives of the file at `path`
fn packet_sizes(path: &Path) -> Vec<usize> {
    let path = path.to_str().unwrap();
    let args = [
        "-v",
        "error",
        "-show_entries",
        "packet=size",
        "-of",
        "csv=p=0",
        path,
    ];
    let (listed, _) = run_tool(&ffprobe(), &args);

    listed.lines().map(|line| line.parse().unwrap()).collect()
}

/// The FLAC encoder's files, each walked frame by frame from its first
/// frame: mono and stereo of 16 bits, 24 bits of samples whose low bits are
/// 0, silence, and the predictors of each compression level, fixed and of
/// linear prediction. Each frame is as long as ffprobe's packet of it, to
/// the file's end
#[test]
fn each_frame_the_encoder_writes_is_as_long_as_ffprobes_packet_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let tone = "sine=frequency=440:sample_rate=44100:duration=2";
    let noise = "anoisesrc=color=pink:sample_rate=48000:duration=2";
    let silence = "anullsrc=sample_rate=44100:channel_layout=mono";
    let cases: [(&str, &str, &[&str], u32); 7] = [
        ("mono", tone, &["-ac", "1"], 16),
        ("stereo", noise, &["-ac", "2"], 16),
        (
            "level-0",
            noise,
            &["-ac", "2", "-compression_level", "0"],
            16,
        ),
        (
            "level-12",
            noise,
            &["-ac", "2", "-compression_level", "12"],
            16,
        ),
        (
            "24-bit",
            noise,
            &["-sample_fmt", "s32", "-bits_per_raw_sample", "24"],
            24,
        ),
        (
            "wasted",
            tone,
            &["-sample_fmt", "s32", "-bits_per_raw_sample", "24"],
            24,
        ),
        ("silence", silence, &["-t", "1"], 16),
    ];

    for (name, source, args, stream_bits) in cases {
        let file = format!("{name}.flac");
        let input = ["-f", "lavfi", "-i", source];
        let path = ffmpeg_to_file(
            dir.path(),
            &file,
            &[&input[..], args, &["-c:a", "flac"]].concat(),
        );
        let bytes = std::fs::read(&path).unwrap();
        let mut frames = frames_of_file(&bytes);

        let sizes = packet_sizes(&path);
        assert!(sizes.len() > 5, "{name}: {} packets", sizes.len());
        for (n, size) in sizes.iter().enumerate() {
            assert_eq!(
                flac_frame_length(frames, stream_bits),
                Some(*size),
                "{name}: {n}"
            );
            frames = &frames[*size..];
        }
        assert!(frames.is_empty(), "{name}");
    }
}

/// A frame of one channel of 16 bits and of 4096 samples in a verbatim
/// subframe: a header of 6 bytes, the subframe's header of a byte, the
/// samples of 2 bytes each, and the CRC-16. 8,201 bytes in all, also where
/// bytes follow it. A frame cut short, and bytes that start with no sync
/// code, have no length
#[test]
fn a_verbatim_frame_is_as_long_as_its_samples_and_a_cut_frame_has_no_length() {
    // the sync code and a fixed block size, a block of 4096 at 44.1 kHz,
    // mono of 16 bits, frame 0, and the header's CRC-8 left at 0
    let mut frame = vec![0xFF, 0xF8, 12 << 4 | 9, 0x08, 0, 0];
    // a verbatim subframe without wasted bits
    frame.push(0x02);
    frame.extend((0..4096u32).flat_map(|n| ((n % 0x6000) as i16).to_be_bytes()));
    frame.extend([0, 0]);
    assert_eq!(frame.len(), 8201);

    assert_eq!(flac_frame_length(&frame, 16), Some(8201));
    let tagged = [&frame[..], b"TAG", &[0; 125]].concat();
    assert_eq!(flac_frame_length(&tagged, 16), Some(8201));
    assert_eq!(flac_frame_length(&frame[..8200], 16), None);
    assert_eq!(flac_frame_length(b"APETAGEX", 16), None);
}

/// A frame of one channel of 16 bits, 4096 samples, whose subframe is of a
/// fixed predictor of order 2 (type 10). Its residual is one partition that
/// escapes the Rice code with 7 bits of each sample (RFC 9639, 9.2.7.1):
/// the warm-up of 2 samples of 16 bits, 2 bits of the coding method, 4 of
/// the partition order, 4 of the escape code, 5 of the bits and 4,094
/// samples of 7 bits. 32 + 15 + 28,658 bits, after the subframe's header
/// of 8 bits: 28,713 bits, 3,590 bytes once padded. 3,598 bytes with the
/// header of 6 and the CRC-16
#[test]
fn a_fixed_subframe_whose_residual_escapes_is_as_long_as_its_raw_bits() {
    let mut frame = vec![0xFF, 0xF8, 12 << 4 | 9, 0x08, 0, 0];
    let mut bits = BitWriter::new(Vec::new());
    // the zero bit, type 10 and no wasted bits
    bits.write::<8, u8>(10 << 1).unwrap();
    bits.write::<32, u32>(0x0102_0304).unwrap();
    bits.write::<2, u8>(0).unwrap();
    bits.write::<4, u8>(0).unwrap();
    bits.write::<4, u8>(0b1111).unwrap();
    bits.write::<5, u8>(7).unwrap();
    for n in 0..4094u32 {
        bits.write::<7, u8>((n % 128) as u8).unwrap();
    }
    // the writer is given only at a byte's start
    while bits.writer().is_none() {
        bits.write_bit(false).unwrap();
    }
    frame.extend(bits.into_writer());
    frame.extend([0, 0]);
    assert_eq!(frame.len(), 3598);

    assert_eq!(flac_frame_length(&frame, 16), Some(3598));
}

/// `bits` to the end of their last byte, padded with zero bits
fn padded(mut bits: BitWriter<Vec<u8>>) -> Vec<u8> {
    // the writer is given only at a byte's start
    while bits.writer().is_none() {
        bits.write_bit(false).unwrap();
    }

    bits.into_writer()
}

/// A frame of right/side stereo, channel assignment 9, whose channel 0 is
/// the side channel (RFC 9639, 9.1). A side channel takes a bit more than
/// the frame's 16 bits a sample. Its subframe is verbatim: 4096 samples of
/// 17 bits, every bit 1. The right channel's subframe is constant: a sample
/// of 16 bits. After the header of 6 bytes, the two subframes' headers of 8
/// bits each and 69,648 bits of samples take 8,708 bytes. 8,716 with the
/// CRC-16. Where the side channel were read as channel 1, the right
/// channel's header would be read amid the side channel's bits of 1, and
/// a subframe's header starts with a bit of 0
#[test]
fn a_right_side_frame_is_as_long_as_its_side_channel_of_a_bit_more() {
    // a block of 4096 at 44.1 kHz, right/side of 16 bits, frame 0, and the
    // header's CRC-8 left at 0
    let mut frame = vec![0xFF, 0xF8, 12 << 4 | 9, 9 << 4 | 4 << 1, 0, 0];
    let mut bits = BitWriter::new(Vec::new());
    // the zero bit, a verbatim subframe and no wasted bits
    bits.write::<8, u8>(1 << 1).unwrap();
    for _ in 0..4096 {
        bits.write::<17, u32>(0x1_FFFF).unwrap();
    }
    // the zero bit, a constant subframe and no wasted bits
    bits.write::<8, u8>(0).unwrap();
    bits.write::<16, u16>(0x0123).unwrap();
    frame.extend(padded(bits));
    frame.extend([0, 0]);
    assert_eq!(frame.len(), 8716);

    assert_eq!(flac_frame_length(&frame, 16), Some(8716));
}

/// A frame whose header states its sample rate in tens of Hz, rate code 14:
/// 16 bits after the frame's number (RFC 9639, 9.1). Here 4410
/// tens of Hz, 44.1 kHz. The header is 8 bytes with its CRC-8, the verbatim
/// subframe of one channel a byte of its header and 4096 samples of 16 bits.
/// 8,203 bytes with the CRC-16
#[test]
fn a_frame_whose_header_states_its_rate_in_tens_of_hz_is_read_past_the_rate() {
    // a block of 4096 and a rate in tens of Hz, mono of 16 bits, frame 0,
    // 4410 tens of Hz, and the header's CRC-8 left at 0
    let mut frame = vec![0xFF, 0xF8, 12 << 4 | 14, 0x08, 0];
    frame.extend(4410u16.to_be_bytes());
    frame.push(0);
    // a verbatim subframe without wasted bits
    frame.push(0x02);
    frame.extend((0..4096u32).flat_map(|n| ((n % 0x6000) as i16).to_be_bytes()));
    frame.extend([0, 0]);
    assert_eq!(frame.len(), 8203);

    assert_eq!(flac_frame_length(&frame, 16), Some(8203));
}
