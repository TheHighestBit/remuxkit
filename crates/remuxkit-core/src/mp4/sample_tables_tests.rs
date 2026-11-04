use std::io::{self, Cursor};

use super::Mp4Error;
use super::movie::{Movie, Track};
use super::sample_tables::{Sample, SampleCountMismatch};
use crate::testing::{
    Mp4File, Mp4RandomAccess, Mp4Sample, Mp4Track, hvcc, mp4_box, mp4_full_box, visual_entry,
};

fn read(file: &[u8]) -> Result<Movie, Mp4Error> {
    Movie::read(&mut Cursor::new(file))
}

/// A file of `u64::MAX` bytes that reads `head`, then zeros
struct LongFile {
    head: Vec<u8>,
    at: u64,
}

impl io::Read for LongFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = (buf.len() as u64).min(u64::MAX - self.at) as usize;
        for (i, byte) in buf[..n].iter_mut().enumerate() {
            let at = self.at.saturating_add(i as u64);
            *byte = usize::try_from(at)
                .ok()
                .and_then(|at| self.head.get(at))
                .copied()
                .unwrap_or(0);
        }

        self.at += n as u64;

        Ok(n)
    }
}

impl io::Seek for LongFile {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        self.at = match to {
            io::SeekFrom::Start(at) => at,
            io::SeekFrom::End(back) => u64::MAX.saturating_add_signed(back),
            io::SeekFrom::Current(by) => self.at.saturating_add_signed(by),
        };

        Ok(self.at)
    }
}

/// A video track of `samples`, whose bytes are each of `sizes`, filled
/// with the sample's number
fn video(track_id: u32, sizes: &[usize]) -> Mp4Track {
    let entry = visual_entry(b"hvc1", 64, 48, &[mp4_box(b"hvcC", &hvcc(&[]))]);
    let samples = (sizes.iter().enumerate())
        .map(|(n, &size)| Mp4Sample::new(&vec![n as u8; size], 1001))
        .collect();

    Mp4Track::new(track_id, b"vide", entry, 24000, samples)
}

fn tracks(file: &Mp4File) -> Vec<Track> {
    read(&file.bytes()).unwrap().tracks
}

fn samples(track: &Track) -> Vec<Sample> {
    track.tables.samples().collect()
}

/// A body of a table: its count, then each entry's words
fn table(entries: &[&[u32]]) -> Vec<u8> {
    let mut body = (entries.len() as u32).to_be_bytes().to_vec();
    for entry in entries {
        entry
            .iter()
            .for_each(|word| body.extend(word.to_be_bytes()));
    }

    body
}

#[test]
fn samples_in_the_chunks_of_several_tracks_lie_where_their_bytes_are() {
    let mut first = video(1, &[5, 9, 3, 7, 11, 2, 4, 6, 8, 10]);
    first.chunk_sizes = vec![3, 2, 4];
    let mut second = video(2, &[6; 7]);
    second.chunk_sizes = vec![2, 5];

    let forms: [fn(&mut Mp4Track); 6] = [
        |_| {},
        |track| track.large_offsets = true,
        |track| track.compact_sizes = Some(16),
        |track| track.compact_sizes = Some(8),
        |track| {
            track.compact_sizes = Some(4);
            track.samples.iter_mut().for_each(|s| s.bytes.truncate(15));
        },
        |track| {
            track.constant_size = true;
            track.samples.iter_mut().for_each(|s| s.bytes.resize(6, 0));
        },
    ];
    for form in forms {
        let (mut first, mut second) = (first.clone(), second.clone());
        form(&mut first);
        form(&mut second);
        let file = Mp4File::new(vec![first, second]);
        let bytes = file.bytes();

        for (track, built) in read(&bytes).unwrap().tracks.iter().zip(&file.tracks) {
            let samples = samples(track);
            let found: Vec<&[u8]> = (samples.iter())
                .map(|s| &bytes[s.offset as usize..s.offset as usize + s.size as usize])
                .collect();
            let expected: Vec<&[u8]> = built.samples.iter().map(|s| &s.bytes[..]).collect();
            assert_eq!(found, expected);
            let times: Vec<u64> = samples.iter().map(|s| s.decode_time).collect();
            assert_eq!(
                times,
                (0..samples.len() as u64)
                    .map(|n| n * 1001)
                    .collect::<Vec<_>>()
            );
            assert!(samples.iter().all(|s| s.duration == 1001 && s.sync));
        }

        let chunks: Vec<u32> = samples(&tracks(&file)[0]).iter().map(|s| s.chunk).collect();
        assert_eq!(chunks, [0, 0, 0, 1, 1, 2, 2, 2, 2, 3]);
    }
}

#[test]
fn decode_times_add_up_the_durations_and_offsets_are_signed_in_either_version() {
    let durations = [1001, 1001, 2002, 1001, 500, 500, 500];
    let offsets = [2002, -1001, 0, 3003, -1001, -1001, 0];
    for version in [0, 1] {
        let mut track = video(1, &[4; 7]);
        for (sample, (&duration, &offset)) in
            track.samples.iter_mut().zip(durations.iter().zip(&offsets))
        {
            sample.duration = duration;
            sample.composition_offset = offset;
        }

        track.ctts_version = version;

        let samples = samples(&tracks(&Mp4File::new(vec![track]))[0]);
        let times: Vec<(u64, u32, i32)> = (samples.iter())
            .map(|s| (s.decode_time, s.duration, s.composition_offset))
            .collect();
        assert_eq!(
            times,
            [
                (0, 1001, 2002),
                (1001, 1001, -1001),
                (2002, 2002, 0),
                (4004, 1001, 3003),
                (5005, 500, -1001),
                (5505, 500, -1001),
                (6005, 500, 0),
            ]
        );
    }
}

#[test]
fn a_ctts_shorter_than_the_track_leaves_the_last_samples_at_their_decode_times() {
    let mut track = video(1, &[4; 5]);
    track.table_boxes = vec![mp4_full_box(b"ctts", 0, 0, &table(&[&[2, 1001]]))];

    let samples = samples(&tracks(&Mp4File::new(vec![track]))[0]);
    let offsets: Vec<i32> = samples.iter().map(|s| s.composition_offset).collect();
    assert_eq!(offsets, [1001, 1001, 0, 0, 0]);
}

#[test]
fn sync_samples_come_from_stss_and_from_rap_groups() {
    let sync_flags = |track: Mp4Track| -> Vec<bool> {
        samples(&tracks(&Mp4File::new(vec![track]))[0])
            .iter()
            .map(|s| s.sync)
            .collect()
    };

    let mut listed = video(1, &[4; 6]);
    for n in [1, 2, 4, 5] {
        listed.samples[n].sync = false;
    }

    assert_eq!(
        sync_flags(listed.clone()),
        [true, false, false, true, false, false]
    );

    // without an stss, or with an empty one as mkvmerge reads it, every
    // sample is a sync sample
    assert_eq!(sync_flags(video(1, &[4; 3])), [true; 3]);
    let mut empty = video(1, &[4; 3]);
    empty.table_boxes = vec![mp4_full_box(b"stss", 0, 0, &table(&[]))];
    assert_eq!(sync_flags(empty), [true; 3]);

    let mut unsorted = video(1, &[4; 5]);
    unsorted.table_boxes = vec![mp4_full_box(b"stss", 0, 0, &table(&[&[4], &[1], &[9]]))];
    assert_eq!(sync_flags(unsorted), [true, false, false, true, false]);

    // descriptions 1 and 2 are `rap `; 0 is no group, and 3 names none
    let mut grouped = listed;
    let groups = Mp4RandomAccess::new(2, vec![(1, 0), (1, 1), (1, 3), (2, 2), (1, 0)]);
    grouped.random_access = Some(groups.clone());
    assert_eq!(
        sync_flags(grouped.clone()),
        [true, true, false, true, true, false]
    );

    // each layout of `sgpd` and `sbgp` gives the same groups
    for (sgpd_version, default_length, sbgp_version) in
        [(0, 1, 0), (1, 0, 0), (1, 3, 1), (2, 1, 0), (2, 0, 1)]
    {
        let mut track = grouped.clone();
        track.random_access = Some(Mp4RandomAccess {
            sgpd_version,
            default_length,
            sbgp_version,
            ..groups.clone()
        });
        let layout = (sgpd_version, default_length, sbgp_version);
        assert_eq!(
            sync_flags(track),
            [true, true, false, true, true, false],
            "{layout:?}"
        );
    }

    // samples past the groups' runs are in none
    grouped.random_access = Some(Mp4RandomAccess::new(1, vec![(2, 0), (1, 1)]));
    assert_eq!(sync_flags(grouped), [true, false, true, true, false, false]);
}

#[test]
fn chunk_runs_of_empty_chunks_are_passed_over() {
    let mut track = video(1, &[3, 4, 5, 6, 7]);
    track.chunk_sizes = vec![2, 3];
    let file = Mp4File::new(vec![track.clone()]);
    let bytes = file.bytes();
    let built = samples(&read(&bytes).unwrap().tracks[0]);
    let (first, second) = (built[0].offset as u32, built[2].offset as u32);

    // the five samples in chunks 1 and 3 of four, with chunks 2 and 4 empty
    track.table_boxes = vec![
        mp4_full_box(
            b"stsc",
            0,
            0,
            &table(&[&[1, 2, 1], &[2, 0, 1], &[3, 3, 1], &[4, 0, 1]]),
        ),
        mp4_full_box(b"stco", 0, 0, &table(&[&[first], &[0], &[second], &[0]])),
    ];
    let bytes = Mp4File::new(vec![track]).bytes();
    let movie = read(&bytes).unwrap();
    let samples = samples(&movie.tracks[0]);
    assert_eq!(movie.tracks[0].tables.mismatch(), None);
    let places: Vec<(u64, u32)> = samples.iter().map(|s| (s.offset, s.chunk)).collect();
    let built: Vec<(u64, u32)> = (built.iter())
        .map(|s| (s.offset, if s.chunk == 0 { 0 } else { 2 }))
        .collect();
    assert_eq!(places, built);
}

#[test]
fn tables_that_disagree_give_the_least_count_and_say_so() {
    let short_times = mp4_full_box(b"stts", 0, 0, &table(&[&[4, 1001]]));
    let short_chunks = mp4_full_box(b"stco", 0, 0, &table(&[&[100], &[200]]));
    let long_times = mp4_full_box(b"stts", 0, 0, &table(&[&[5, 1001], &[3, 2002]]));

    for (replacement, count, timed, chunked) in [
        (short_times, 4, 4, 5),
        (short_chunks, 2, 5, 2),
        (long_times, 5, 8, 5),
    ] {
        let mut track = video(1, &[4; 5]);
        track.table_boxes = vec![replacement];

        let tracks = tracks(&Mp4File::new(vec![track]));
        let tables = &tracks[0].tables;
        assert_eq!(tables.count(), count);
        assert_eq!(tables.samples().count(), count as usize);
        assert_eq!(
            tables.mismatch(),
            Some(SampleCountMismatch {
                sized: 5,
                timed,
                chunked,
            })
        );
    }

    let agreeing = tracks(&Mp4File::new(vec![video(1, &[4; 5])]));
    assert_eq!(agreeing[0].tables.mismatch(), None);
}

#[test]
fn a_sample_found_by_its_number_is_the_one_the_walk_reaches() {
    let mut track = video(1, &[3, 8, 1, 4, 4, 9, 2, 6, 5, 7, 3, 3, 8]);
    track.chunk_sizes = vec![1, 3, 3, 2, 4];
    let durations = [
        1001, 1001, 500, 500, 500, 2002, 1001, 1001, 1001, 7, 7, 1001, 1001,
    ];
    let offsets = [0, 2002, 2002, -1001, 0, 0, 0, 1001, 1001, 1001, -7, 0, 3];
    for (n, sample) in track.samples.iter_mut().enumerate() {
        sample.duration = durations[n];
        sample.composition_offset = offsets[n];
        sample.sync = n % 4 == 0;
    }

    track.random_access = Some(Mp4RandomAccess::new(
        1,
        vec![(3, 0), (2, 1), (1, 0), (2, 1)],
    ));
    track.ctts_version = 1;

    let tracks = tracks(&Mp4File::new(vec![track]));
    let tables = &tracks[0].tables;
    let all: Vec<Sample> = tables.samples().collect();
    assert_eq!(all.len(), 13);
    for number in 0..=15 {
        let found = tables.samples_from(number);
        let left = 13usize.saturating_sub(number as usize);
        assert_eq!(found.size_hint(), (left, Some(left)), "from {number}");
        assert_eq!(
            found.collect::<Vec<_>>(),
            all.iter()
                .skip(number as usize)
                .copied()
                .collect::<Vec<_>>(),
            "from {number}"
        );
    }
}

#[test]
fn one_size_for_every_sample_counts_no_more_samples_than_the_file_holds() {
    let mut track = video(1, &[100; 4]);
    track.constant_size = true;
    // a million samples of 100 bytes, timed and chunked
    let million: u32 = 1_000_000;
    let stsz = [100u32.to_be_bytes(), million.to_be_bytes()].concat();
    track.table_boxes = vec![
        mp4_full_box(b"stsz", 0, 0, &stsz),
        mp4_full_box(b"stts", 0, 0, &table(&[&[million, 1001]])),
        mp4_full_box(b"stsc", 0, 0, &table(&[&[1, million, 1]])),
    ];
    let file = Mp4File::new(vec![track]).bytes();

    let tracks = read(&file).unwrap().tracks;
    let held = (file.len() / 100) as u32;
    assert_eq!(tracks[0].tables.count(), held);
    let mismatch = tracks[0].tables.mismatch().unwrap();
    assert_eq!(mismatch.sized, held);
}

#[test]
fn a_chunk_holds_the_samples_the_walk_finds_in_it() {
    let mut track = video(1, &[3, 8, 1, 4, 4, 9, 2, 6, 5, 7, 3, 3, 8]);
    track.chunk_sizes = vec![1, 3, 3, 2, 4];
    let durations = [
        1001, 1001, 500, 500, 500, 2002, 1001, 1001, 1001, 7, 7, 1001, 1001,
    ];
    for (n, sample) in track.samples.iter_mut().enumerate() {
        sample.duration = durations[n];
        sample.composition_offset = [0, 2002, -1001][n % 3];
        sample.sync = n % 4 == 1;
    }

    track.random_access = Some(Mp4RandomAccess::new(1, vec![(4, 0), (1, 1)]));
    let read = tracks(&Mp4File::new(vec![track]));
    let tables = &read[0].tables;
    let all: Vec<Sample> = tables.samples().collect();

    let chunks: Vec<_> = tables.chunks().collect();
    let mut first_sample = 0;
    for chunk in &chunks {
        let held = &all[chunk.first_sample as usize..][..chunk.samples as usize];
        assert_eq!(chunk.first_sample, first_sample);
        assert_eq!(chunk.offset, held[0].offset);
        assert_eq!(chunk.decode_time, held[0].decode_time);
        assert_eq!(chunk.composition_offset, held[0].composition_offset);
        assert_eq!(chunk.sync, held[0].sync);
        let size: u64 = held.iter().map(|sample| u64::from(sample.size)).sum();
        let duration: u64 = held.iter().map(|sample| u64::from(sample.duration)).sum();
        assert_eq!((chunk.size, chunk.duration), (size, duration));
        assert!(held.iter().all(|sample| sample.chunk == held[0].chunk));
        first_sample += chunk.samples;
    }

    assert_eq!(first_sample, 13);
    let counts: Vec<u32> = chunks.iter().map(|chunk| chunk.samples).collect();
    assert_eq!(counts, [1, 3, 3, 2, 4]);
}

#[test]
fn the_most_common_duration_is_the_shortest_of_those_most_samples_take() {
    let mut track = video(1, &[1; 9]);
    let durations = [1001, 1001, 500, 1001, 500, 500, 2002, 0, 0];
    for (sample, duration) in track.samples.iter_mut().zip(durations) {
        sample.duration = duration;
    }

    let read = tracks(&Mp4File::new(vec![track]));
    assert_eq!(read[0].tables.most_common_duration(), Some(500));

    let mut still = video(1, &[1; 3]);
    still
        .samples
        .iter_mut()
        .for_each(|sample| sample.duration = 0);
    let read = tracks(&Mp4File::new(vec![still]));
    assert_eq!(read[0].tables.most_common_duration(), None);
}

#[test]
fn chunk_offsets_take_64_bits() {
    let mut track = video(1, &[10, 20]);
    track.chunk_sizes = vec![2];
    track.large_offsets = true;
    let far = 5u64 << 30;
    let co64 = [&1u32.to_be_bytes()[..], &far.to_be_bytes()].concat();
    track.table_boxes = vec![mp4_full_box(b"co64", 0, 0, &co64)];

    let samples = samples(&tracks(&Mp4File::new(vec![track]))[0]);
    let offsets: Vec<u64> = samples.iter().map(|s| s.offset).collect();
    assert_eq!(offsets, [far, far + 10]);
}

#[test]
fn chunk_runs_out_of_order_and_sizes_of_other_widths_fail() {
    let malformed = |replacement: Vec<u8>| {
        let mut track = video(1, &[4; 3]);
        track.compact_sizes = Some(8);
        track.table_boxes = vec![replacement];
        matches!(
            read(&Mp4File::new(vec![track]).bytes()),
            Err(Mp4Error::Malformed { .. })
        )
    };

    assert!(malformed(mp4_full_box(
        b"stsc",
        0,
        0,
        &table(&[&[2, 1, 1]])
    )));
    assert!(malformed(mp4_full_box(
        b"stsc",
        0,
        0,
        &table(&[&[1, 1, 1], &[3, 1, 1], &[3, 2, 1]])
    )));
    assert!(malformed(mp4_full_box(
        b"stz2",
        0,
        0,
        &[0, 0, 0, 12, 0, 0, 0, 3, 0, 4, 0, 4, 0, 4]
    )));
    assert!(malformed(mp4_full_box(
        b"stz2",
        0,
        0,
        &[0, 0, 0, 16, 0, 0, 0, 3, 0, 4, 0, 4]
    )));
    assert!(!malformed(mp4_full_box(
        b"stsc",
        0,
        0,
        &table(&[&[1, 2, 1], &[2, 1, 1]])
    )));
}

#[test]
fn a_track_whose_tables_claim_u32_max_samples_is_walked_to_its_end() {
    let most = u32::MAX;
    let far = 1u64 << 40;
    let mut track = video(1, &[4]);
    track.large_offsets = true;
    // the first half of the samples in a `rap ` group, and the last in `stss`
    track.random_access = Some(Mp4RandomAccess::new(1, vec![(most / 2, 1)]));
    // each sample of `most` bytes and `most` ticks, all in one chunk
    let stsz = [most.to_be_bytes(), most.to_be_bytes()].concat();
    let co64 = [&1u32.to_be_bytes()[..], &far.to_be_bytes()].concat();
    track.table_boxes = vec![
        mp4_full_box(b"stsz", 0, 0, &stsz),
        mp4_full_box(b"stts", 0, 0, &table(&[&[most, most]])),
        mp4_full_box(b"ctts", 1, 0, &table(&[&[most, i32::MIN as u32]])),
        mp4_full_box(b"stss", 0, 0, &table(&[&[most]])),
        mp4_full_box(b"stsc", 0, 0, &table(&[&[1, most, 1]])),
        mp4_full_box(b"co64", 0, 0, &co64),
    ];

    // a file long enough to hold every sample
    let head = Mp4File::new(vec![track]).bytes();
    let mut long = LongFile { head, at: 0 };
    let tracks = Movie::read(&mut long).unwrap().tracks;
    let tables = &tracks[0].tables;
    assert_eq!((tables.count(), tables.mismatch()), (most, None));
    let places = |from: u32| -> Vec<(u64, u64, i32, bool)> {
        (tables.samples_from(from))
            .take(5)
            .map(|s| (s.offset, s.decode_time, s.composition_offset, s.sync))
            .collect()
    };
    let at = |number: u32| u64::from(number) * u64::from(most);

    let half = most / 2;
    let at_the_group_end = places(half - 1);
    assert_eq!(
        at_the_group_end[..2],
        [
            (far + at(half - 1), at(half - 1), i32::MIN, true),
            (far + at(half), at(half), i32::MIN, false),
        ]
    );
    // the offsets saturate past 64 bits, and the decode times do not
    assert_eq!(
        places(most - 3),
        [
            (u64::MAX, at(most - 3), i32::MIN, false),
            (u64::MAX, at(most - 2), i32::MIN, false),
            (u64::MAX, at(most - 1), i32::MIN, true),
        ]
    );
    assert_eq!(tables.samples_from(most).next(), None);
}
