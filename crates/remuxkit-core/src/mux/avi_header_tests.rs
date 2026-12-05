//! The header list of an AVI file, written by hand: a chunk is its code,
//! its size in 32 bits little-endian and its data, padded to an even size.
//! A list is `LIST`, its size, its type and its chunks (the AVI RIFF file
//! reference, Microsoft)

use super::avi_header::{AviStream, avi_streams};

/// A chunk of `code` holding `data`, padded to an even size
fn chunk(code: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut bytes = code.to_vec();
    bytes.extend((data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(data);
    if data.len() % 2 == 1 {
        bytes.push(0);
    }

    bytes
}

/// A list of `kind` holding `chunks`
fn list(kind: &[u8; 4], chunks: &[Vec<u8>]) -> Vec<u8> {
    let mut data = kind.to_vec();
    for each in chunks {
        data.extend_from_slice(each);
    }

    chunk(b"LIST", &data)
}

/// A stream header of `kind` at `rate` ÷ `scale` units a second. dwScale
/// follows fccType, fccHandler, dwFlags, wPriority, wLanguage and
/// dwInitialFrames (`AVISTREAMHEADER`)
fn stream_header(kind: &[u8; 4], scale: u32, rate: u32) -> Vec<u8> {
    let mut header = kind.to_vec();
    header.extend([0; 16]);
    header.extend(scale.to_le_bytes());
    header.extend(rate.to_le_bytes());
    header.resize(56, 0);

    chunk(b"strh", &header)
}

/// The head of an AVI file whose header list is `header_list`, and an empty
/// `movi` list behind it
fn avi_file(header_list: Vec<u8>) -> Vec<u8> {
    let mut form = b"AVI ".to_vec();
    form.extend(header_list);
    form.extend(list(b"movi", &[]));

    chunk(b"RIFF", &form)
}

/// A picture's format of 41 bytes is padded to 42. The chunk behind it
/// starts past the pad byte, and so does the next stream list
#[test]
fn a_chunk_of_odd_size_is_padded_to_an_even_one() {
    let dir = tempfile::tempdir().unwrap();
    let picture_format: Vec<u8> = (1..=41).collect();
    let sound_format: Vec<u8> = (101..=130).collect();
    let picture = list(
        b"strl",
        &[
            stream_header(b"vids", 1001, 24000),
            chunk(b"strf", &picture_format),
            chunk(b"indx", &[0; 24]),
        ],
    );
    let sound = list(
        b"strl",
        &[
            stream_header(b"auds", 1152, 44100),
            chunk(b"strf", &sound_format),
        ],
    );
    let header_list = list(b"hdrl", &[chunk(b"avih", &[0; 56]), picture, sound]);
    let path = dir.path().join("in.avi");
    std::fs::write(&path, avi_file(header_list)).unwrap();

    let streams = avi_streams(&path).unwrap();

    let expected = [
        AviStream {
            kind: *b"vids",
            scale: 1001,
            rate: 24000,
            format: picture_format,
        },
        AviStream {
            kind: *b"auds",
            scale: 1152,
            rate: 44100,
            format: sound_format,
        },
    ];
    assert_eq!(streams, expected);
}

/// A header list of more than 16 MiB is not read. The file's head names the
/// size it states
#[test]
fn a_header_list_of_more_than_16_mib_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut bytes = b"RIFF".to_vec();
    bytes.extend(u32::MAX.to_le_bytes());
    bytes.extend(b"AVI LIST");
    bytes.extend(((16 << 20) + 5u32).to_le_bytes());
    bytes.extend(b"hdrl");
    bytes.extend(chunk(b"avih", &[0; 56]));
    let path = dir.path().join("in.avi");
    std::fs::write(&path, bytes).unwrap();

    assert_eq!(
        avi_streams(&path),
        Err("its header list states 16777221 bytes".to_owned())
    );
}

/// The read passes over 256 chunks ahead of the header list at the most,
/// and 16 MiB of them. Three `JUNK` chunks ahead of it are passed over, and
/// so are 256. 257 fail by name, and so does a chunk that states 16 MiB and
/// 2 bytes
#[test]
fn the_chunks_ahead_of_the_header_list_are_passed_over_up_to_a_bound() {
    let dir = tempfile::tempdir().unwrap();
    let picture = list(
        b"strl",
        &[stream_header(b"vids", 1, 25), chunk(b"strf", &[0; 40])],
    );
    let header_list = list(b"hdrl", &[chunk(b"avih", &[0; 56]), picture]);
    let with_junk_ahead = |junk: usize| {
        let mut form = b"AVI ".to_vec();
        for _ in 0..junk {
            form.extend(chunk(b"JUNK", &[0; 2]));
        }
        form.extend(header_list.clone());
        form.extend(list(b"movi", &[]));
        let path = dir.path().join(format!("{junk}.avi"));
        std::fs::write(&path, chunk(b"RIFF", &form)).unwrap();

        avi_streams(&path)
    };

    for junk in [3, 256] {
        assert_eq!(with_junk_ahead(junk).map(|streams| streams.len()), Ok(1));
    }
    assert_eq!(
        with_junk_ahead(257),
        Err("it holds more than 256 chunks ahead of its header list".to_owned())
    );

    let mut form = b"AVI JUNK".to_vec();
    form.extend(((16 << 20) + 2u32).to_le_bytes());
    let path = dir.path().join("large.avi");
    std::fs::write(&path, chunk(b"RIFF", &form)).unwrap();
    assert_eq!(
        avi_streams(&path),
        Err("it holds more than 16 MiB of chunks ahead of its header list".to_owned())
    );
}

/// A RIFF form of another type than `AVI ` is no AVI file
#[test]
fn a_riff_form_of_another_type_is_no_avi() {
    let dir = tempfile::tempdir().unwrap();
    let form = [&b"WAVE"[..], &chunk(b"fmt ", &[0; 16])].concat();
    let path = dir.path().join("in.avi");
    std::fs::write(&path, chunk(b"RIFF", &form)).unwrap();

    assert_eq!(
        avi_streams(&path),
        Err("it is no RIFF form of AVI".to_owned())
    );
}

/// The header list is the first list of type `hdrl` among the form's
/// chunks. A list of another type ahead of it is passed over, and so is a
/// chunk of 2 bytes
#[test]
fn a_list_of_another_type_ahead_of_the_header_list_is_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    let picture = list(
        b"strl",
        &[stream_header(b"vids", 1, 25), chunk(b"strf", &[0; 40])],
    );
    let header_list = list(b"hdrl", &[chunk(b"avih", &[0; 56]), picture]);
    let mut form = b"AVI ".to_vec();
    form.extend(list(b"INFO", &[chunk(b"ISFT", b"made\0")]));
    form.extend(chunk(b"JUNK", &[0; 2]));
    form.extend(header_list);
    form.extend(list(b"movi", &[]));
    let path = dir.path().join("in.avi");
    std::fs::write(&path, chunk(b"RIFF", &form)).unwrap();

    let streams = avi_streams(&path).unwrap();

    let expected = AviStream {
        kind: *b"vids",
        scale: 1,
        rate: 25,
        format: vec![0; 40],
    };
    assert_eq!(streams, [expected]);
}
