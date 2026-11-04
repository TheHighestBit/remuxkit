use std::io::Cursor;

use super::movie::Movie;
use crate::testing::{
    Mp4Edit, Mp4File, Mp4RandomAccess, Mp4Sample, Mp4Track, hvcc, mp4_box, mp4_full_box,
    sample_entry, sound_entry, visual_entry,
};

/// Built files of every table form, with samples of a few bytes
fn built_files() -> Vec<Vec<u8>> {
    let hevc = visual_entry(b"hvc1", 64, 48, &[mp4_box(b"hvcC", &hvcc(&[]))]);
    let mut video = Mp4Track::new(
        1,
        b"vide",
        hevc,
        24000,
        (0..9)
            .map(|n| Mp4Sample {
                composition_offset: [2002, -1001, 0][n % 3],
                sync: n % 4 == 0,
                ..Mp4Sample::new(&[n as u8; 3], 1001)
            })
            .collect(),
    );
    video.chunk_sizes = vec![2, 3, 1];
    video.edits = Some(vec![Mp4Edit::new(375, 2002)]);
    video.references = vec![(*b"chap", vec![9]), (*b"hint", vec![2])];
    video.name = Some(b"video".to_vec());

    let aac = sound_entry(
        b"mp4a",
        0,
        2,
        16,
        48000,
        &[mp4_full_box(b"esds", 0, 0, &[3, 0])],
    );
    let mut audio = Mp4Track::new(
        2,
        b"soun",
        aac,
        48000,
        (0..6)
            .map(|n| Mp4Sample::new(&[0xA0 | n as u8; 2], 1024))
            .collect(),
    );
    audio.edits = Some(vec![Mp4Edit::new(10, -1), Mp4Edit::new(120, 1024)]);
    audio.compact_sizes = Some(8);
    audio.large_offsets = true;
    audio.long_headers = true;

    let mut text = Mp4Track::new(
        3,
        b"sbtl",
        sample_entry(
            b"tx3g",
            &[0; 30],
            &[mp4_box(b"ftab", &[0, 1, 0, 1, 1, b'A'])],
        ),
        1000,
        (0..4).map(|n| Mp4Sample::new(&[0, n], 500)).collect(),
    );
    text.compact_sizes = Some(4);
    text.random_access = Some(Mp4RandomAccess::new(1, vec![(1, 0), (2, 1)]));

    let pcm = sound_entry(b"in24", 2, 2, 24, 96000, &[mp4_box(b"wave", &[0; 8])]);
    let mut quicktime_audio = Mp4Track::new(4, b"soun", pcm, 96000, vec![]);
    quicktime_audio.samples = (0..5).map(|n| Mp4Sample::new(&[n; 6], 1)).collect();
    quicktime_audio.constant_size = true;
    quicktime_audio.chunk_sizes = vec![4];

    let mut front = Mp4File::new(vec![video.clone(), audio.clone()]);
    front.moov_first = true;
    let mut back = Mp4File::new(vec![video, audio, text]);
    back.large_mdat = true;
    back.long_header = true;
    back.leading_boxes = vec![mp4_box(b"free", &[0; 3]), mp4_box(b"mdat", &[])];
    let mut quicktime = Mp4File::new(vec![quicktime_audio]);
    quicktime.brands = Some((*b"qt  ", vec![*b"qt  "]));

    vec![front.bytes(), back.bytes(), quicktime.bytes()]
}

/// Reads `file`, and walks every track's samples when it reads
fn read_and_walk(file: &[u8]) {
    let movie = match Movie::read(&mut Cursor::new(file)) {
        Ok(movie) => movie,
        Err(error) => {
            let _ = error.to_string();
            return;
        }
    };

    for track in &movie.tracks {
        let _ = track.refusal.map(|refusal| refusal.to_string());
        let tables = &track.tables;
        let count = tables.count();
        // a forged count may run to billions of samples
        let walked = tables.samples().take(10_000).count();
        assert!(walked <= count as usize);
        for from in [0, count / 2, count.saturating_sub(1), count, u32::MAX] {
            let _ = tables.samples_from(from).take(100).count();
        }
    }
}

#[test]
fn a_cut_copy_of_a_file_fails_or_reads_but_never_panics() {
    for file in built_files() {
        for length in 0..file.len() {
            read_and_walk(&file[..length]);
        }
    }
}

#[test]
fn a_copy_with_any_byte_flipped_fails_or_reads_but_never_panics() {
    for file in built_files() {
        let mut damaged = file.clone();
        for at in 0..file.len() {
            for flip in [0xFF, 0x80, 0x01] {
                damaged[at] ^= flip;
                read_and_walk(&damaged);
                damaged[at] ^= flip;
            }
        }
    }
}

#[test]
fn a_copy_with_any_size_or_count_overwritten_fails_or_reads_but_never_panics() {
    let words = [0, 1, 7, 8, 9, 0x7FFF_FFFF, 0x8000_0000, 0xFFFF_FFFF];
    for file in built_files() {
        let mut damaged = file.clone();
        for at in 0..file.len().saturating_sub(4) {
            let kept: [u8; 4] = file[at..at + 4].try_into().unwrap();
            for word in words {
                damaged[at..at + 4].copy_from_slice(&u32::to_be_bytes(word));
                read_and_walk(&damaged);
            }

            damaged[at..at + 4].copy_from_slice(&kept);
        }
    }
}
