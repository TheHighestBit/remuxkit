use std::io::Cursor;

use super::clock::{Move, TrackClock};
use super::enhancement_layer::{EnhancementLayerSets, with_enhancement_layer_sets};
use super::entry::MatroskaEntry;
use super::file_order::{FileOrderReader, TrackBlocks};
use super::movie::Movie;
use crate::dovi::{EL_WRAPPER, length_prefixed_units};
use crate::testing::{
    Mp4Edit, Mp4File, Mp4RandomAccess, Mp4Sample, Mp4Track, colr, dolby_vision_box, dops, esds,
    hevc_frame, hvcc, mp4_box, mp4_full_box, sample_entry, sound_entry, timed_text_entry,
    timed_text_sample, visual_entry,
};

/// The most frames of a damaged copy the walk reads
const MOST_FRAMES_READ: usize = 200;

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

    vec![
        front.bytes(),
        back.bytes(),
        quicktime.bytes(),
        entries_file(),
    ]
}

/// A file of entries whose configuration boxes the table parses, with
/// samples the payload changes read: HEVC with an `hvcE` and an EL, AAC,
/// styled `tx3g`, big-endian float PCM, Opus and VobSub
fn entries_file() -> Vec<u8> {
    let el = |nal: &[u8]| [&EL_WRAPPER[..], nal].concat();
    let units: Vec<Vec<u8>> = vec![
        vec![0x46, 0x01, 0x50],
        vec![0x26, 0x01, 0xAA],
        el(&[0x46, 0x01, 0x50]),
        el(&[0x26, 0x01, 0xAB]),
        vec![0x7C, 0x01, 0x19],
    ];
    let unit: Vec<&[u8]> = units.iter().map(Vec::as_slice).collect();
    let hevc = visual_entry(
        b"hev1",
        64,
        48,
        &[
            mp4_box(b"hvcC", &hvcc(&[&[0x40, 0x01, 0x0C]])),
            colr(9, 16, 9, false),
            dolby_vision_box(b"dvcC", 7, 6, true, 6),
            mp4_box(b"hvcE", &hvcc(&[&[0x40, 0x01, 0x0D], &[0x42, 0x01, 0x01]])),
        ],
    );
    let mut video = Mp4Track::new(1, b"vide", hevc, 600, vec![]);
    video.samples = (0..3)
        .map(|_| Mp4Sample::new(&hevc_frame(&unit), 24))
        .collect();
    video.edits = Some(vec![Mp4Edit::new(100, -1), Mp4Edit::new(100, 0)]);

    let aac = sound_entry(b"mp4a", 0, 2, 16, 48000, &[esds(0x40, Some(&[0x11, 0x90]))]);
    let aac = Mp4Track::new(2, b"soun", aac, 48000, vec![Mp4Sample::new(&[1; 4], 1024)]);
    let styled = timed_text_sample("ab\ncd", &[(0, 2), (3, 9)]);
    let text = Mp4Track::new(
        3,
        b"sbtl",
        timed_text_entry(),
        1000,
        vec![Mp4Sample::new(&styled, 500), Mp4Sample::new(&[0, 0], 500)],
    );
    let floats = sound_entry(b"fl32", 0, 1, 32, 48000, &[]);
    let mut pcm = Mp4Track::new(4, b"soun", floats, 48000, vec![]);
    pcm.samples = (0..4).map(|n| Mp4Sample::new(&[n; 4], 1)).collect();
    pcm.constant_size = true;
    pcm.chunk_sizes = vec![3];
    let opus = sound_entry(b"Opus", 0, 2, 16, 48000, &[dops(2, 312, 48000)]);
    let vobsub = sample_entry(b"mp4s", &[], &[esds(0xE0, Some(&[0x10; 64]))]);
    let small = |track_id, handler, entry| {
        Mp4Track::new(
            track_id,
            handler,
            entry,
            1000,
            vec![Mp4Sample::new(&[2; 3], 20)],
        )
    };

    let tracks = vec![
        video,
        aac,
        text,
        pcm,
        small(5, b"soun", opus),
        small(6, b"subp", vobsub),
    ];

    Mp4File::new(tracks).bytes()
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

        let _ = tables.chunks().take(10_000).count();
    }

    read_frames(&movie, file);
}

/// Makes the entry and the clock of each track of `movie`, and reads their
/// frames, when it can
fn read_frames(movie: &Movie, file: &[u8]) {
    let mut sets = None;
    let mut timed = Vec::new();
    for track in &movie.tracks {
        let entry = match MatroskaEntry::read(movie, track, &mut Cursor::new(file)) {
            Ok(entry) => entry,
            Err(error) => {
                let _ = error.to_string();
                continue;
            }
        };
        let _ = entry.track_entry_data(1);
        if let Some(hvce) = &entry.enhancement_layer {
            sets = EnhancementLayerSets::of_hvce(hvce).ok().flatten();
        }

        if let Ok(clock) = TrackClock::of(track, movie.timescale, entry.packing) {
            let _ = clock.carry_edit_refusal();
            timed.push((entry, clock));
        }
    }

    let moved = Move::of(timed.iter().map(|(_, clock)| clock));
    let blocks = (timed.iter())
        .map(|(entry, clock)| TrackBlocks::new(entry.track_id, clock, moved, entry.payload))
        .collect();
    let mut reader = FileOrderReader::new(Cursor::new(file), movie.file_length, blocks).unwrap();
    for _ in 0..MOST_FRAMES_READ {
        match reader.next() {
            Ok(Some(frame)) => {
                if let Some(sets) = &sets {
                    let (nals, _) = length_prefixed_units(frame.data, 4);
                    let _ = with_enhancement_layer_sets(nals, true, sets);
                }
            }
            Ok(None) => break,
            Err(error) => {
                let _ = error.to_string();
                break;
            }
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
