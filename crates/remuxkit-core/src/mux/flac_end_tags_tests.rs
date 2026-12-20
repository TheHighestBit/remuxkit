//! A FLAC file that ends with tags: an ID3v1 tag of 128 bytes, an APE tag
//! whose footer of 32 bytes states its length and whether a header of 32
//! bytes stands ahead of it, and an ID3v2 tag whose footer of 10 bytes
//! states its length (ID3v2.4, 3.4). ffmpeg's stream holds the tags in the
//! file's last packet. mkvmerge writes the file's frames without them, as
//! it writes the file without tags [measured].
//!
//! A FLAC frame ends with a CRC-16 of its bytes (RFC 9639, 9.3). The tags
//! come off where the packet without them ends with its CRC. A packet whose
//! own last bytes read as a tag ends with its CRC whole, and keeps them.
//! Each frame written by hand here holds a header, one verbatim subframe of
//! 16 bits and the CRC (RFC 9639, 9)

use std::path::Path;
use std::time::Duration;

use muxkit::Packet;

use super::MuxError;
use super::flac_end_tags::FlacEndTags;
use super::piped_sound_tests::{encoded_tone, sound_alone_job, written};
use super::tests::run;
use crate::probe::end_tags_of_file;

/// An ID3v1 tag: `TAG` and 125 bytes of fields
fn id3v1() -> Vec<u8> {
    let mut tag = b"TAG".to_vec();
    tag.extend(b"A title".iter().chain(&[0; 118]));

    tag
}

/// An APEv2 tag of one item, with a header where `with_header`. Its
/// footer states the bytes of the item and the footer, and in its flags'
/// top bit that a header stands ahead
fn ape(with_header: bool) -> Vec<u8> {
    let value = b"A title";
    let item = [
        &(value.len() as u32).to_le_bytes()[..],
        &[0; 4],
        b"Title\0",
        value,
    ]
    .concat();
    let size = item.len() as u32 + 32;
    let flags = u32::from(with_header) << 31;
    let field = |flags: u32| [2000, size, 1, flags].map(u32::to_le_bytes).concat();
    let footer = [&b"APETAGEX"[..], &field(flags), &[0; 8]].concat();
    // the header's flags say that it is the header, in bit 29
    let header = [&b"APETAGEX"[..], &field(flags | 1 << 29), &[0; 8]].concat();

    match with_header {
        true => [header, item, footer].concat(),
        false => [item, footer].concat(),
    }
}

/// `ape(false)` whose footer states `more` bytes more than the tag takes,
/// or fewer where `more` is negative. The size follows the footer's
/// preamble and its version
fn ape_stating(more: i32) -> Vec<u8> {
    let mut tag = ape(false);
    let at = tag.len() - 32 + 12;
    let size = u32::from_le_bytes(tag[at..at + 4].try_into().unwrap());
    tag[at..at + 4].copy_from_slice(&size.saturating_add_signed(more).to_le_bytes());

    tag
}

/// An ID3v2.4 tag of one frame, with a footer. The header and the footer
/// state the frame's bytes in four bytes of seven bits each
fn id3v2_with_footer() -> Vec<u8> {
    let frame = [&b"TIT2"[..], &[0, 0, 0, 8], &[0, 0], b"\0A title"].concat();
    let size = [0, 0, 0, frame.len() as u8];
    let header = [&b"ID3"[..], &[4, 0, 0x10], &size].concat();
    let footer = [&b"3DI"[..], &[4, 0, 0x10], &size].concat();

    [header, frame, footer].concat()
}

/// The CRC-8 of a FLAC frame's header: polynomial x^8 + x^2 + x + 1,
/// initial value 0 (RFC 9639, 9.1.8)
fn crc8(bytes: &[u8]) -> u8 {
    let mut crc = 0u8;
    for byte in bytes {
        crc ^= byte;
        for _ in 0..8 {
            crc = match crc & 0x80 {
                0 => crc << 1,
                _ => crc << 1 ^ 0x07,
            };
        }
    }

    crc
}

/// The CRC-16 that ends a FLAC frame: polynomial x^16 + x^15 + x^2 + 1,
/// initial value 0 (RFC 9639, 9.3)
fn crc16(bytes: &[u8]) -> u16 {
    let mut crc = 0u16;
    for byte in bytes {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            crc = match crc & 0x8000 {
                0 => crc << 1,
                _ => crc << 1 ^ 0x8005,
            };
        }
    }

    crc
}

/// The samples of each frame written by hand: mono, 16 bits, 44.1 kHz
const FRAME_SAMPLES: usize = 4096;

/// FLAC frame `number` of a stream of a fixed block size, of
/// `FRAME_SAMPLES` samples in one verbatim subframe (RFC 9639, 9.1 and
/// 9.2). The header holds the sync code and a fixed block size (FF F8), a
/// block of 4096 (12) at 44.1 kHz (9), mono of 16 bits (08), the frame's
/// number in one byte, and its CRC-8. The subframe's header names a
/// verbatim subframe (02), and its samples follow big-endian
fn verbatim_frame(number: u8, samples: &[i16]) -> Vec<u8> {
    assert!(number < 0x80 && samples.len() == FRAME_SAMPLES);
    let mut frame = vec![0xFF, 0xF8, 12 << 4 | 9, 0x08, number];
    frame.push(crc8(&frame));
    frame.push(0x02);
    frame.extend(samples.iter().flat_map(|sample| sample.to_be_bytes()));
    frame.extend(crc16(&frame).to_be_bytes());

    frame
}

/// The samples of frame `number`. Each lies from 0 to 0x6FFF, so that no
/// byte of 0xFF reads as the start of a frame's sync code
fn samples_of(number: usize) -> Vec<i16> {
    let values = (0..FRAME_SAMPLES).map(|n| ((number * 7919 + n * 131) % 0x7000) as i16);

    values.collect()
}

/// A FLAC file of `frames`: the marker, and a STREAMINFO that states a
/// fixed block of 4096, 44.1 kHz, one channel of 16 bits and the samples
/// of every frame, with no frame size and no MD5 (RFC 9639, 8.2)
fn flac_file(frames: &[Vec<u8>]) -> Vec<u8> {
    let samples = (frames.len() * FRAME_SAMPLES) as u64;
    let rate_and_more = 44_100u64 << 44 | 15 << 36 | samples;
    let mut info = [4096u16, 4096].map(u16::to_be_bytes).concat();
    info.extend([0; 6]);
    info.extend(rate_and_more.to_be_bytes());
    info.extend([0; 16]);
    let header = [0x80, 0, 0, info.len() as u8];

    [&b"fLaC"[..], &header, &info, &frames.concat()].concat()
}

/// The frames of the FLAC file `file`: its bytes after the marker and each
/// metadata block (RFC 9639, 8.1)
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

/// A packet of the output: its time and its duration in nanoseconds, and
/// its bytes
type Given = (u128, Option<u128>, Vec<u8>);

/// The packets of the output of the FLAC file at `path`
fn packets_of(path: &Path) -> Vec<Given> {
    let job = sound_alone_job(path.to_owned(), None);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{path:?}");
    let (_, _, packets) = written(&job);
    let packets = packets.into_iter().map(|packet| {
        let lasts = packet.duration.map(|lasts| lasts.as_nanos());
        (packet.time.as_nanos(), lasts, packet.bytes)
    });

    packets.collect()
}

/// The bytes of `packets`, end to end
fn joined(packets: &[Given]) -> Vec<u8> {
    packets
        .iter()
        .flat_map(|(.., bytes)| bytes.clone())
        .collect()
}

/// A FLAC file goes out with the frames, the times and the durations it
/// has without the tags at its end, for each tag and for two of them. The
/// blocks end to end are the file's frames, so the last block ends where
/// the last frame ends
#[test]
fn the_tags_at_a_flac_files_end_are_cut_off_its_last_block() {
    let dir = tempfile::tempdir().unwrap();
    let plain = encoded_tone(dir.path(), "plain.flac", 44_100, &["-c:a", "flac"], "flac");
    let file = std::fs::read(&plain).unwrap();
    let expected = packets_of(&plain);
    assert!(expected.len() > 5, "{} packets", expected.len());
    let cases = [
        ("id3v1", id3v1()),
        ("ape", ape(false)),
        ("ape-header", ape(true)),
        ("ape-id3v1", [ape(true), id3v1()].concat()),
        ("id3v2", id3v2_with_footer()),
        ("id3v2-id3v1", [id3v2_with_footer(), id3v1()].concat()),
    ];

    for (name, tags) in cases {
        let path = dir.path().join(format!("{name}.flac"));
        std::fs::write(&path, [&file[..], &tags].concat()).unwrap();

        let given = packets_of(&path);

        assert_eq!(given.len(), expected.len(), "{name}");
        for (n, (packet, frame)) in given.iter().zip(&expected).enumerate() {
            assert!(packet == frame, "{name}: block {n} is not frame {n}");
        }
        assert!(joined(&given) == frames_of_file(&file), "{name}");
    }
}

/// A file whose last frame's own last bytes read as a tag has no tag. The
/// probe reads one, an ID3v1 tag of 128 bytes in one file and an APE tag
/// that states 64 bytes in the other. The last block keeps those bytes,
/// and the blocks end to end are the file's frames, as mkvmerge writes them
/// [measured]
#[test]
fn a_flac_frame_whose_last_bytes_read_as_a_tag_keeps_them() {
    let dir = tempfile::tempdir().unwrap();
    // the last 128 bytes of a frame are the last 63 samples and the CRC
    let mut id3v1_like = samples_of(2);
    id3v1_like[FRAME_SAMPLES - 63] = i16::from_be_bytes(*b"TA");
    id3v1_like[FRAME_SAMPLES - 62] = i16::from_be_bytes(*b"G ");
    // the last 32 bytes are the last 15 samples and the CRC: an APE footer
    // of version 2000 that states 64 bytes of one item, and no header
    let footer = [&b"APETAGEX"[..], &[0xD0, 7, 0, 0, 64, 0, 0, 0, 1], &[0; 13]].concat();
    let mut ape_like = samples_of(2);
    for (n, pair) in footer.chunks(2).enumerate() {
        ape_like[FRAME_SAMPLES - 15 + n] = i16::from_be_bytes([pair[0], pair[1]]);
    }

    for (name, last, stated) in [("id3v1", id3v1_like, 128), ("ape", ape_like, 64)] {
        let frames = [
            verbatim_frame(0, &samples_of(0)),
            verbatim_frame(1, &samples_of(1)),
            verbatim_frame(2, &last),
        ];
        let file = flac_file(&frames);
        let path = dir.path().join(format!("{name}.flac"));
        std::fs::write(&path, &file).unwrap();
        assert_eq!(end_tags_of_file(&path).map(|tags| tags.bytes), Some(stated));

        let given = packets_of(&path);

        assert_eq!(given.len(), 3, "{name}");
        assert!(joined(&given) == frames.concat(), "{name}");
    }
}

/// A file whose tags state more bytes or fewer than they take, one that
/// ends with two ID3v1 tags, and one whose APE footer states more bytes than
/// the last frame and the tag take. Neither the last packet without the
/// stated bytes nor the packet whole is a frame whose CRC holds. The last
/// block ends where the last frame's subframes end, and its CRC holds
/// there. The blocks are the frames of the file without the tags, as
/// mkvmerge writes them [measured, mkvmerge v100]. The job warns once of
/// the bytes it cut off, which the warning counts
#[test]
fn a_flac_file_whose_tags_state_another_length_is_cut_where_its_last_frame_ends() {
    let dir = tempfile::tempdir().unwrap();
    let plain = encoded_tone(dir.path(), "plain.flac", 44_100, &["-c:a", "flac"], "flac");
    let file = std::fs::read(&plain).unwrap();
    let expected = packets_of(&plain);
    let mut stating_20_000 = ape(false);
    // the footer's size, after its preamble and its version
    let at = stating_20_000.len() - 32 + 12;
    stating_20_000[at..at + 4].copy_from_slice(&20_000u32.to_le_bytes());
    let cases = [
        ("more", ape_stating(60)),
        ("fewer", ape_stating(-20)),
        ("twice", [id3v1(), id3v1()].concat()),
        ("20000", stating_20_000),
    ];

    for (name, tags) in cases {
        let path = dir.path().join(format!("{name}.flac"));
        std::fs::write(&path, [&file[..], &tags].concat()).unwrap();
        let job = sound_alone_job(path, None);

        let warnings = run(&job).unwrap();

        assert_eq!(warnings.len(), 1, "{name}: {warnings:?}");
        let cut = format!("the last {} bytes left out", tags.len());
        assert!(warnings[0].contains(&cut), "{name}: {warnings:?}");
        let (_, _, packets) = written(&job);
        let given: Vec<Given> = (packets.into_iter())
            .map(|packet| {
                let lasts = packet.duration.map(|lasts| lasts.as_nanos());
                (packet.time.as_nanos(), lasts, packet.bytes)
            })
            .collect();
        assert!(given == expected, "{name}");
    }
}

/// A file whose last frame is damaged, its CRC wrong, and that ends with a
/// tag. Neither the stated length, nor the packet whole, nor the end of the
/// frame's subframes leaves a frame whose CRC holds. The last frame does not
/// read, and the track goes out without it, with one warning: the blocks,
/// their times and their durations are those of the file of the frames
/// ahead of it. So it goes for an ID3v1 tag, and for an APE tag. mkvmerge
/// leaves such a frame out too [measured, mkvmerge v100]
#[test]
fn a_flac_file_whose_last_frame_does_not_hold_its_crc_goes_out_without_it() {
    let dir = tempfile::tempdir().unwrap();
    let ahead = [
        verbatim_frame(0, &samples_of(0)),
        verbatim_frame(1, &samples_of(1)),
    ];
    let without = dir.path().join("without.flac");
    std::fs::write(&without, flac_file(&ahead)).unwrap();
    let expected = packets_of(&without);
    assert_eq!(expected.len(), 2);
    let mut last = verbatim_frame(2, &samples_of(2));
    let crc_at = last.len() - 2;
    last[crc_at] ^= 0xFF;
    let frames = [ahead[0].clone(), ahead[1].clone(), last];

    for (name, tags) in [("id3v1", id3v1()), ("ape", ape(true))] {
        let path = dir.path().join(format!("{name}.flac"));
        std::fs::write(&path, [flac_file(&frames), tags].concat()).unwrap();
        let job = sound_alone_job(path, None);

        let warnings = run(&job).unwrap();

        assert_eq!(warnings.len(), 1, "{name}: {warnings:?}");
        let (_, _, packets) = written(&job);
        let given: Vec<Given> = (packets.into_iter())
            .map(|packet| {
                let lasts = packet.duration.map(|lasts| lasts.as_nanos());
                (packet.time.as_nanos(), lasts, packet.bytes)
            })
            .collect();
        assert!(given == expected, "{name}");
    }
}

/// A packet of one frame, `bytes`
fn packet_of(bytes: &[u8]) -> Packet<'_> {
    Packet::new(Duration::ZERO, bytes)
}

/// The tags come off the packet that ends with them, and off no other. A
/// packet after it means the tags were not at the stream's end, and the
/// read fails. A stream that no packet of ends with the tags fails at its
/// end. A packet of the tags alone is no frame, and fails the read
#[test]
fn the_tags_come_off_the_last_packet_and_the_read_fails_without_it() {
    let dir = tempfile::tempdir().unwrap();
    let tags = id3v1();
    let first = verbatim_frame(0, &samples_of(0));
    let second = verbatim_frame(1, &samples_of(1));
    let path = dir.path().join("in.flac");
    std::fs::write(&path, [&first[..], &second, &tags].concat()).unwrap();
    let last = [&second[..], &tags].concat();

    let mut read = FlacEndTags::of_file(&path, 16).unwrap();
    let mut ahead = packet_of(&first);
    read.cut_off(&mut ahead).unwrap();
    assert_eq!(ahead.frames.only(), Some(&first[..]));
    assert!(matches!(read.check_cut(), Err(MuxError::Failed(_))));
    let mut tagged = packet_of(&last);
    read.cut_off(&mut tagged).unwrap();
    assert_eq!(tagged.frames.only(), Some(&second[..]));
    read.check_cut().unwrap();
    let mut after = packet_of(&first);
    assert!(matches!(read.cut_off(&mut after), Err(MuxError::Failed(_))));

    let mut read = FlacEndTags::of_file(&path, 16).unwrap();
    let mut alone = packet_of(&tags);
    assert!(matches!(read.cut_off(&mut alone), Err(MuxError::Failed(_))));
}
