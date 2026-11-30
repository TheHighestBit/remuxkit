//! The tables of a fragmented track against a model of ISO/IEC 14496-12,
//! 8.8, and the shapes of file that the adversarial review of step 7b
//! found the reader wrong on

use std::io::Cursor;

use super::clock::{Move, Packing, TrackClock};
use super::fragments_tests::{
    BASE_DATA_OFFSET, DATA_OFFSET, DEFAULT_BASE_IS_MOOF, DEFAULT_DURATION, DEFAULT_FLAGS,
    DEFAULT_SIZE, DEPENDS_ON_ANOTHER, FIRST_SAMPLE_FLAGS, NOT_SYNC, SAMPLE_COMPOSITION_OFFSET,
    SAMPLE_DURATION, SAMPLE_FLAGS, SAMPLE_SIZE, init, moof, read, room, samples_of, tfdt, tfdt64,
    tfhd, track, traf, trex, trun,
};
use super::movie::{Movie, Refusal};
use super::sample_tables::Sample;
use crate::testing::{
    Mp4File, Mp4RandomAccess, Mp4Run, Mp4Sample, Mp4Track, mp4_box, mp4_full_box, mp4_mvex,
    pcm_sound_entry, with_fragments,
};

/// A time in nanoseconds takes 63 bits, which is 292 years. A fragment
/// that decodes later refuses its track by name, and the reader's walks of
/// such a track's samples and chunks end
#[test]
fn a_fragment_that_decodes_later_than_the_reader_counts_refuses_its_track() {
    let init = init(&[1, 2], &[trex(1, 1, 40, 10, 0), trex(2, 1, 40, 10, 0)]);
    let of = |track_id: u32, time: u64| {
        let boxes = [
            tfhd(track_id, DEFAULT_BASE_IS_MOOF, &[]),
            tfdt64(time),
            trun(0, DATA_OFFSET, 3, &[600]),
        ];
        moof(&[traf(&boxes)])
    };
    // at 1000 ticks a second: 292 years and a day, and a time that the
    // samples' durations take past 64 bits
    let a_day = 86_400_000;
    let past_63_bits = i64::MAX as u64 / 1_000_000 + a_day;
    let file = [
        init,
        of(1, past_63_bits),
        of(2, u64::MAX - 10),
        room(10_000),
    ]
    .concat();
    let movie = read(&file);
    for track_id in [1, 2] {
        let track = movie.track(track_id).unwrap();
        assert_eq!(track.refusal, Some(Refusal::FragmentTime), "{track_id}");
        assert_eq!(
            track.tables.samples().count(),
            track.tables.count() as usize
        );
        assert!(track.tables.chunks().count() <= 1);
        assert!(TrackClock::of(track, movie.timescale, Packing::Samples).is_err());
    }
}

/// A `moov` whose `stco` lists chunks that no `stsc` run covers (so
/// the track has no sample of its own, and its tables agree), then a
/// fragment. The samples and the chunks must name the same bytes
#[test]
fn chunks_that_no_stsc_run_covers_take_no_part_once_fragments_follow() {
    let mut own = track(1, Vec::new());
    let stco = [2u32, 111, 222].map(u32::to_be_bytes);
    own.table_boxes = vec![mp4_full_box(b"stco", 0, 0, stco.as_flattened())];
    let mut file = Mp4File::new(vec![own]);
    file.moov_first = true;
    file.movie_boxes = vec![mp4_box(b"mvex", &trex(1, 1, 1, 4, 0))];
    let init = file.bytes();
    let moof_at = init.len() as u64;
    let boxes = [
        tfhd(1, DEFAULT_BASE_IS_MOOF, &[]),
        trun(0, DATA_OFFSET, 100, &[600]),
    ];
    let file = [init, moof(&[traf(&boxes)]), room(10_000)].concat();
    let movie = read(&file);
    let track = movie.track(1).unwrap();
    assert_eq!(track.refusal, None);
    assert_eq!(track.tables.mismatch(), None);
    let first = track.tables.samples().next().unwrap();
    let chunk = track.tables.chunks().next().unwrap();
    assert_eq!(first.offset, moof_at + 600, "the sample");
    assert_eq!(chunk.offset, moof_at + 600, "the chunk");
}

/// A model sample
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Told {
    offset: u64,
    size: u32,
    decode_time: u64,
    duration: u32,
    composition_offset: i32,
    sync: bool,
}

fn told(sample: &Sample) -> Told {
    Told {
        offset: sample.offset,
        size: sample.size,
        decode_time: sample.decode_time,
        duration: sample.duration,
        composition_offset: sample.composition_offset,
        sync: sample.sync,
    }
}

struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u32) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as u32) % n.max(1)
    }

    fn chance(&mut self, of: u32) -> bool {
        self.below(of) == 0
    }
}

fn is_sync_by_spec(flags: u32) -> bool {
    flags & NOT_SYNC == 0 && (flags >> 24) & 3 != 1
}

/// Checks `samples()`, `samples_from(n)` for every n and `chunks()` of
/// `track_id` of `file` against `model`, whose runs (chunks) start at the
/// sample numbers `run_starts` from the first fragment sample on
fn check_against_model(
    label: &str,
    file: &[u8],
    track_id: u32,
    model: &[Told],
    own: usize,
    run_starts: &[usize],
) {
    let movie = read(file);
    let track = movie.track(track_id).unwrap();
    assert_eq!(track.refusal, None, "{label}");
    let tables = &track.tables;
    let all: Vec<Told> = tables.samples().map(|s| told(&s)).collect();
    assert_eq!(all, model, "{label}: samples()");
    assert_eq!(tables.count() as usize, model.len(), "{label}: count");
    for from in 0..=model.len() {
        let rest: Vec<Told> = tables.samples_from(from as u32).map(|s| told(&s)).collect();
        assert_eq!(rest, model[from..], "{label}: samples_from({from})");
    }

    // the chunks cover every sample once, in order; each agrees with the
    // model on its first sample and on its sums
    let mut next = 0usize;
    let mut starts = Vec::new();
    for chunk in tables.chunks() {
        assert_eq!(chunk.first_sample as usize, next, "{label}: chunk order");
        let of_chunk = &model[next..next + chunk.samples as usize];
        let first = of_chunk[0];
        assert_eq!(
            chunk.offset, first.offset,
            "{label}: chunk offset at {next}"
        );
        assert_eq!(
            chunk.decode_time, first.decode_time,
            "{label}: chunk time at {next}"
        );
        let size: u64 = of_chunk.iter().map(|s| u64::from(s.size)).sum();
        let duration: u64 = of_chunk.iter().map(|s| u64::from(s.duration)).sum();
        assert_eq!(chunk.size, size, "{label}: chunk size at {next}");
        assert_eq!(
            chunk.duration, duration,
            "{label}: chunk duration at {next}"
        );
        assert_eq!(
            chunk.composition_offset, first.composition_offset,
            "{label}: chunk offset of composition at {next}"
        );
        assert_eq!(chunk.sync, first.sync, "{label}: chunk sync at {next}");
        // a chunk's samples lie one after another
        let mut at = first.offset;
        for sample in of_chunk {
            assert_eq!(
                sample.offset, at,
                "{label}: samples of a chunk lie together"
            );
            at += u64::from(sample.size);
        }
        if next >= own {
            starts.push(next);
        }
        next += chunk.samples as usize;
    }
    assert_eq!(next, model.len(), "{label}: chunks cover the samples");
    assert_eq!(starts, run_starts, "{label}: a run is a chunk");
}

/// Random `moov` tables of every form, then random fragments of two
/// tracks, against a model written from ISO/IEC 14496-12, 8.8
#[test]
fn random_tables_and_fragments_agree_with_a_model_of_the_format() {
    let mut rng = Lcg(0x5eed);
    for round in 0..3000 {
        // the tables of `moov`
        let own_count = rng.below(6) as usize;
        let same_size = rng.chance(4);
        let own: Vec<Mp4Sample> = (0..own_count)
            .map(|n| {
                let size = if same_size {
                    3
                } else {
                    1 + rng.below(6) as usize
                };
                Mp4Sample {
                    composition_offset: [0, 0, 20, 40][rng.below(4) as usize],
                    sync: !rng.chance(3),
                    ..Mp4Sample::new(
                        &vec![n as u8 + 1; size],
                        [10, 10, 20][rng.below(3) as usize],
                    )
                }
            })
            .collect();
        let mut first = track(1, own.clone());
        first.chunk_sizes =
            [vec![1], vec![2], vec![3, 1], vec![1, 2]][rng.below(4) as usize].clone();
        let mut form = "listed";
        if same_size && own_count > 0 && rng.chance(2) {
            first.constant_size = true;
            form = "constant";
        } else if rng.chance(3) {
            first.compact_sizes = Some([4u8, 8, 16][rng.below(3) as usize]);
            form = "compact";
        }
        first.large_offsets = rng.chance(4);
        if own_count > 0 && rng.chance(3) {
            let runs = vec![(1 + rng.below(own_count as u32), 1), (2, 0), (1, 1)];
            first.random_access = Some(Mp4RandomAccess::new(1, runs));
        }
        let second = track(2, Vec::new());
        let mut file = Mp4File::new(vec![first, second]);
        file.moov_first = true;
        let trex_values = [
            (
                1u32,
                [0u32, 30][rng.below(2) as usize],
                7u32,
                [0, NOT_SYNC][rng.below(2) as usize],
            ),
            (2u32, 25, 5, 0),
        ];
        let trexes: Vec<Vec<u8>> = trex_values
            .iter()
            .map(|&(id, duration, size, flags)| trex(id, 1, duration, size, flags))
            .collect();
        file.movie_boxes = vec![mp4_box(b"mvex", &trexes.concat())];
        let flat = file.bytes();
        let own_model: Vec<Told> = samples_of(&flat, 1).iter().map(told).collect();
        assert_eq!(own_model.len(), own_count);

        let mut models: [Vec<Told>; 2] = [own_model.clone(), Vec::new()];
        let mut ends: [u64; 2] = [own_model.iter().map(|s| u64::from(s.duration)).sum(), 0];
        let mut run_starts: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
        let mut out = flat.clone();
        let moofs = rng.below(5);
        for _ in 0..moofs {
            let moof_at = out.len() as u64;
            let mut trafs = Vec::new();
            let mut traf_before_ended = moof_at;
            let traf_count = 1 + rng.below(3);
            for nth in 0..traf_count {
                let which = rng.below(2) as usize;
                let (id, trex_duration, trex_size, trex_flags) = trex_values[which];
                let mut tfhd_flags = 0;
                let mut fields = Vec::new();
                let mut duration = trex_duration;
                let mut size = trex_size;
                let mut flags = trex_flags;
                let base = if rng.chance(4) {
                    tfhd_flags |= BASE_DATA_OFFSET;
                    let base = 3000 + u64::from(rng.below(500));
                    fields.extend(base.to_be_bytes());
                    base
                } else if rng.chance(2) {
                    tfhd_flags |= DEFAULT_BASE_IS_MOOF;
                    moof_at
                } else if nth == 0 {
                    moof_at
                } else {
                    traf_before_ended
                };
                if rng.chance(3) {
                    tfhd_flags |= DEFAULT_DURATION;
                    duration = 15;
                    fields.extend(duration.to_be_bytes());
                }
                if rng.chance(3) {
                    tfhd_flags |= DEFAULT_SIZE;
                    size = 9;
                    fields.extend(size.to_be_bytes());
                }
                if rng.chance(3) {
                    tfhd_flags |= DEFAULT_FLAGS;
                    flags = [0, NOT_SYNC, DEPENDS_ON_ANOTHER][rng.below(3) as usize];
                    fields.extend(flags.to_be_bytes());
                }
                let mut boxes = vec![tfhd(id, tfhd_flags, &fields)];
                let mut starts = ends[which];
                match rng.below(4) {
                    0 => boxes.push(tfdt64(starts)),
                    1 => {
                        starts += 1 + u64::from(rng.below(1000));
                        boxes.push(if rng.chance(2) {
                            tfdt64(starts)
                        } else {
                            tfdt(starts as u32)
                        });
                    }
                    _ => {}
                }

                let mut time = starts;
                let mut follows = base;
                let samples_before = models[which].len();
                let truns = 1 + rng.below(3);
                for _ in 0..truns {
                    let count = rng.below(4);
                    let mut flags_of_run = 0;
                    let mut words = Vec::new();
                    let at = if rng.chance(2) {
                        flags_of_run |= DATA_OFFSET;
                        let offset = 2000 + rng.below(2000) as i32
                            - (base as i32 - moof_at as i32).min(1500);
                        words.push(offset as u32);
                        base.wrapping_add_signed(offset.into())
                    } else {
                        follows
                    };
                    let first_flags = if rng.chance(3) {
                        flags_of_run |= FIRST_SAMPLE_FLAGS;
                        let first = [0, NOT_SYNC][rng.below(2) as usize];
                        words.push(first);
                        Some(first)
                    } else {
                        None
                    };
                    for field in [
                        SAMPLE_DURATION,
                        SAMPLE_SIZE,
                        SAMPLE_FLAGS,
                        SAMPLE_COMPOSITION_OFFSET,
                    ] {
                        if rng.chance(2) {
                            flags_of_run |= field;
                        }
                    }
                    let mut byte = at;
                    let model = &mut models[which];
                    if count > 0 {
                        run_starts[which].push(model.len());
                    }
                    for n in 0..count {
                        let mut of_sample = (duration, size, flags, 0i32);
                        if flags_of_run & SAMPLE_DURATION != 0 {
                            of_sample.0 = [10, 20, 33][rng.below(3) as usize];
                            words.push(of_sample.0);
                        }
                        if flags_of_run & SAMPLE_SIZE != 0 {
                            of_sample.1 = 1 + rng.below(8);
                            words.push(of_sample.1);
                        }
                        if flags_of_run & SAMPLE_FLAGS != 0 {
                            of_sample.2 = [0, NOT_SYNC, DEPENDS_ON_ANOTHER][rng.below(3) as usize];
                            words.push(of_sample.2);
                        }
                        if flags_of_run & SAMPLE_COMPOSITION_OFFSET != 0 {
                            of_sample.3 = [0, 40, -20][rng.below(3) as usize];
                            words.push(of_sample.3 as u32);
                        }
                        // a run states the first sample's flags or each
                        // sample's (8.8.8). Of both, each sample's stand
                        let states_each = flags_of_run & SAMPLE_FLAGS != 0;
                        let own_flags = match first_flags {
                            Some(first) if n == 0 && !states_each => first,
                            _ => of_sample.2,
                        };
                        model.push(Told {
                            offset: byte,
                            size: of_sample.1,
                            decode_time: time,
                            duration: of_sample.0,
                            composition_offset: of_sample.3,
                            sync: is_sync_by_spec(own_flags),
                        });
                        byte += u64::from(of_sample.1);
                        time += u64::from(of_sample.0);
                    }
                    boxes.push(trun(rng.below(2) as u8, flags_of_run, count, &words));
                    follows = byte;
                }
                // a `tfdt` is the time of its fragment's first sample
                // (8.8.12): without a sample it moves nothing
                if models[which].len() > samples_before {
                    ends[which] = time;
                }
                traf_before_ended = follows;
                trafs.push(traf(&boxes));
            }
            out.extend(moof(&trafs));
            out.extend(room(64));
        }
        out.extend(room(20_000));

        let label = format!("round {round} ({form}, {own_count} own, {moofs} moofs)");
        check_against_model(&label, &out, 1, &models[0], own_count, &run_starts[0]);
        check_against_model(&label, &out, 2, &models[1], 0, &run_starts[1]);
    }
}

/// A `moov` whose tables are odd but agree on their count, then a
/// fragment: a `ctts` longer and shorter than the samples, an `stss` that
/// lists samples past the count, `rap ` groups past the count, an `stsc`
/// run past the last chunk
#[test]
fn odd_tables_of_moov_keep_each_samples_number_under_fragments() {
    let own = || -> Vec<Mp4Sample> {
        (0..4)
            .map(|n| Mp4Sample {
                sync: n == 0,
                ..Mp4Sample::new(&[n as u8 + 1; 3], 10)
            })
            .collect()
    };
    let pairs = |pairs: &[(u32, u32)]| -> Vec<u8> {
        let mut body = (pairs.len() as u32).to_be_bytes().to_vec();
        for (a, b) in pairs {
            body.extend(a.to_be_bytes());
            body.extend(b.to_be_bytes());
        }
        body
    };
    // a name, the boxes that replace the track's own, and each of its
    // samples' composition offsets
    type Case = (&'static str, Vec<Vec<u8>>, [i32; 4]);
    let cases: Vec<Case> = vec![
        ("plain", vec![], [0; 4]),
        (
            "ctts longer",
            vec![mp4_full_box(b"ctts", 0, 0, &pairs(&[(3, 5), (9, 77)]))],
            [5, 5, 5, 77],
        ),
        (
            "ctts shorter",
            vec![mp4_full_box(b"ctts", 0, 0, &pairs(&[(2, 5)]))],
            [5, 5, 0, 0],
        ),
        (
            "stss past the count",
            vec![mp4_full_box(
                b"stss",
                0,
                0,
                &[
                    [0, 0, 0, 4u8],
                    [0, 0, 0, 1],
                    [0, 0, 0, 5],
                    [0, 0, 0, 6],
                    [0, 0, 0, 9],
                ]
                .concat(),
            )],
            [0; 4],
        ),
        (
            "stsc past the last chunk",
            vec![mp4_full_box(
                b"stsc",
                0,
                0,
                &[
                    [0, 0, 0, 2u8],
                    [0, 0, 0, 1],
                    [0, 0, 0, 1],
                    [0, 0, 0, 1],
                    [0, 0, 0, 9],
                    [0, 0, 0, 2],
                    [0, 0, 0, 1],
                ]
                .concat(),
            )],
            [0; 4],
        ),
    ];
    for (label, boxes, offsets) in cases {
        let mut own_track = track(1, own());
        own_track.table_boxes = boxes;
        if label == "plain" {
            own_track.random_access = Some(Mp4RandomAccess::new(1, vec![(2, 0), (9, 1)]));
        }
        let mut file = Mp4File::new(vec![own_track]);
        file.moov_first = true;
        file.movie_boxes = vec![mp4_mvex(&[1])];
        let flat = file.bytes();
        let flat_samples = samples_of(&flat, 1);
        assert_eq!(flat_samples.len(), 4, "{label}");
        let mut later = Mp4Sample::new(b"sixth", 7);
        later.sync = false;
        later.composition_offset = -3;
        let run = Mp4Run {
            track_id: 1,
            decode_time: None,
            samples: vec![
                Mp4Sample::new(b"fifth", 7),
                later,
                Mp4Sample::new(b"7th", 7),
                Mp4Sample {
                    sync: false,
                    ..Mp4Sample::new(b"8th", 7)
                },
            ],
        };
        let fragmented = with_fragments(&flat, &[vec![run]]);
        let movie = read(&fragmented);
        let track = movie.track(1).unwrap();
        assert_eq!(track.refusal, None, "{label}");
        let samples: Vec<Sample> = track.tables.samples().collect();
        assert_eq!(samples.len(), 8, "{label}");
        assert_eq!(
            &samples[..4],
            &flat_samples[..],
            "{label}: the samples of moov stay"
        );
        let own_offsets: Vec<i32> = samples[..4].iter().map(|s| s.composition_offset).collect();
        assert_eq!(own_offsets, offsets, "{label}");
        let rest: Vec<(u32, u64, i32, bool)> = samples[4..]
            .iter()
            .map(|s| (s.size, s.decode_time, s.composition_offset, s.sync))
            .collect();
        assert_eq!(
            rest,
            [
                (5, 40, 0, true),
                (5, 47, -3, false),
                (3, 54, 0, true),
                (3, 61, 0, false)
            ],
            "{label}"
        );
        for from in 0..=8 {
            let from_there: Vec<Sample> = track.tables.samples_from(from).collect();
            assert_eq!(from_there, samples[from as usize..], "{label} from {from}");
        }
        let chunk_samples: u32 = track.tables.chunks().map(|c| c.samples).sum();
        assert_eq!(chunk_samples, 8, "{label}");
        let last = track.tables.chunks().last().unwrap();
        assert_eq!(
            (last.first_sample, last.offset),
            (4, samples[4].offset),
            "{label}"
        );
    }
}

/// A file cut at every byte reads, or fails while its `moov` is not
/// whole. It gives a prefix of the whole file's samples, each sample that
/// is whole in the cut file among them, and tells a cut when a sample is
/// lost
#[test]
fn a_file_cut_at_any_byte_gives_a_prefix_and_tells_what_is_lost() {
    let own = vec![Mp4Sample::new(b"own1", 40), Mp4Sample::new(b"own22", 40)];
    let pcm = pcm_sound_entry(b"sowt", 16, &[]);
    let mut file = Mp4File::new(vec![
        track(1, own),
        Mp4Track::new(2, b"soun", pcm, 48000, Vec::new()),
    ]);
    file.moov_first = true;
    file.movie_boxes = vec![mp4_mvex(&[1, 2])];
    let flat = file.bytes();
    let run = |track_id: u32, tag: u8, count: usize| Mp4Run {
        track_id,
        decode_time: None,
        samples: (0..count)
            .map(|n| Mp4Sample::new(&[tag, n as u8, 0, 1], 40))
            .collect(),
    };
    let whole = with_fragments(
        &flat,
        &[
            vec![run(1, 0x10, 2), run(2, 0x20, 3)],
            vec![run(2, 0x30, 2), run(1, 0x40, 1)],
            vec![run(1, 0x50, 2)],
        ],
    );
    // where the top-level boxes start
    let mut boundaries = Vec::new();
    let mut at = 0usize;
    while at + 8 <= whole.len() {
        boundaries.push(at);
        at += u32::from_be_bytes(whole[at..at + 4].try_into().unwrap()) as usize;
    }
    boundaries.push(whole.len());
    let moov_ends = boundaries[2];
    let reference = read(&whole);
    let of_whole: Vec<Vec<Sample>> = [1, 2]
        .iter()
        .map(|id| reference.track(*id).unwrap().tables.samples().collect())
        .collect();

    let mut unwarned = Vec::new();
    let mut false_alarms = Vec::new();
    let mut dropped_whole = Vec::new();
    for length in 0..=whole.len() {
        let cut = &whole[..length];
        let movie = match Movie::read(&mut Cursor::new(cut)) {
            Ok(movie) => movie,
            Err(error) => {
                assert!(length < moov_ends, "cut at {length}: {error}");
                continue;
            }
        };
        let mut lost = false;
        let mut past_the_end = false;
        for (place, id) in [1u32, 2].iter().enumerate() {
            let track = movie.track(*id).unwrap();
            let samples: Vec<Sample> = track.tables.samples().collect();
            assert!(samples.len() <= of_whole[place].len(), "cut at {length}");
            assert_eq!(
                samples,
                of_whole[place][..samples.len()],
                "cut at {length}: a prefix"
            );
            let whole_in_cut = |s: &Sample| s.offset + u64::from(s.size) <= length as u64;
            past_the_end |= samples.iter().any(|s| !whole_in_cut(s));
            let readable = samples.iter().take_while(|s| whole_in_cut(s)).count();
            let could = of_whole[place]
                .iter()
                .take_while(|s| whole_in_cut(s))
                .count();
            lost |= readable < of_whole[place].len();
            if readable < could {
                dropped_whole.push((length, *id, readable, could));
            }
        }
        let warned = movie.ends_inside_a_fragment || past_the_end;
        if lost && !warned && !boundaries.contains(&length) {
            unwarned.push(length);
        }
        if warned && !lost {
            false_alarms.push(length);
        }
    }
    assert!(unwarned.is_empty() && false_alarms.is_empty() && dropped_whole.is_empty());
}

/// A `moof` whose second `traf` does not read. The plan: such a `moof`
/// ends the tracks with the fragment before it
#[test]
fn a_moof_whose_second_traf_does_not_read_adds_nothing() {
    let init = [
        init(&[1, 2], &[trex(1, 1, 40, 10, 0), trex(2, 1, 40, 10, 0)]),
        room(10_000),
    ]
    .concat();
    let back = (-5000i32) as u32;
    let good = |id: u32| {
        traf(&[
            tfhd(id, DEFAULT_BASE_IS_MOOF, &[]),
            trun(0, DATA_OFFSET, 2, &[back]),
        ])
    };
    let short = traf(&[
        tfhd(2, DEFAULT_BASE_IS_MOOF, &[]),
        trun(0, DATA_OFFSET | SAMPLE_DURATION, 3, &[back, 40]),
    ]);
    let file = [init, moof(&[good(1), good(2)]), moof(&[good(1), short])].concat();
    let movie = read(&file);
    let counts = [1, 2].map(|id| movie.track(id).unwrap().tables.count());
    assert!(movie.ends_inside_a_fragment);
    assert_eq!(counts, [2, 2], "the tracks end with the fragment before");
}

/// Samples that take their size from a default of 0, and state no
/// field: they still last their duration (8.8.8), so the next fragment
/// without a `tfdt` decodes after them
#[test]
fn samples_of_no_bytes_last_their_durations() {
    let init = init(&[1], &[trex(1, 1, 40, 0, 0)]);
    let empty = traf(&[
        tfhd(1, DEFAULT_BASE_IS_MOOF, &[]),
        trun(0, DATA_OFFSET, 3, &[600]),
    ]);
    let sized = traf(&[
        tfhd(1, DEFAULT_BASE_IS_MOOF | DEFAULT_SIZE, &10u32.to_be_bytes()),
        trun(0, DATA_OFFSET, 1, &[600]),
    ]);
    let file = [init, moof(&[empty]), moof(&[sized]), room(10_000)].concat();
    let samples = samples_of(&file, 1);
    let last = samples.last().unwrap();
    assert_eq!(last.decode_time, 120);
}

/// A `moof` ahead of the `moov`, and a `moov` after every fragment
#[test]
fn a_moof_ahead_of_the_moov_is_read() {
    let trexes = [trex(1, 1, 40, 10, 0)];
    let fragment = moof(&[traf(&[tfhd(1, 0, &[]), trun(0, DATA_OFFSET, 2, &[900])])]);
    let mut file = Mp4File::new(vec![track(1, Vec::new())]);
    file.movie_boxes = vec![mp4_box(b"mvex", &trexes.concat())];
    file.leading_boxes = vec![fragment, room(2000)];
    let bytes = file.bytes();
    let moof_at = bytes.windows(4).position(|w| w == b"moof").unwrap() as u64 - 4;
    let samples = samples_of(&bytes, 1);
    let offsets: Vec<u64> = samples.iter().map(|s| s.offset).collect();
    assert_eq!(offsets, [moof_at + 900, moof_at + 910]);
}

/// mkvmerge takes every sample of a track that is no video for a sync
/// sample, whatever its flags say (`r_qtmp4.cpp:892`). ffmpeg reads the
/// flags of any track, and calls a Matroska file broken whose audio has no
/// keyframe
#[test]
fn every_sample_of_a_track_that_is_no_video_is_a_sync_sample() {
    let pcm = pcm_sound_entry(b"sowt", 16, &[]);
    let mut file = Mp4File::new(vec![Mp4Track::new(1, b"soun", pcm, 48000, Vec::new())]);
    file.moov_first = true;
    file.movie_boxes = vec![mp4_box(b"mvex", &trex(1, 1, 1024, 0, NOT_SYNC))];
    let init = file.bytes();
    let boxes = [
        tfhd(1, DEFAULT_BASE_IS_MOOF, &[]),
        trun(0, DATA_OFFSET | SAMPLE_SIZE, 3, &[600, 7, 8, 9]),
    ];
    let file = [init, moof(&[traf(&boxes)]), room(10_000)].concat();
    let sync: Vec<bool> = samples_of(&file, 1).iter().map(|s| s.sync).collect();
    assert_eq!(sync, [true, true, true]);
}

/// A `trun` that states the first sample's flags and each sample's own.
/// mkvmerge and ffmpeg give the first sample its own flags then
/// (`r_qtmp4.cpp:890`; `mov.c:6028-6036`)
#[test]
fn a_samples_own_flags_stand_over_the_runs_first_sample_flags() {
    let init = init(&[1], &[trex(1, 1, 40, 10, 0)]);
    let boxes = [
        tfhd(1, DEFAULT_BASE_IS_MOOF, &[]),
        trun(
            0,
            DATA_OFFSET | FIRST_SAMPLE_FLAGS | SAMPLE_FLAGS,
            2,
            &[600, 0, NOT_SYNC, NOT_SYNC],
        ),
    ];
    let file = [init, moof(&[traf(&boxes)]), room(10_000)].concat();
    let sync: Vec<bool> = samples_of(&file, 1).iter().map(|s| s.sync).collect();
    assert_eq!(sync, [false, false]);
}

/// A `trun` of no samples ahead of the run that holds the fragment's
/// samples. The fragment still decodes from its `tfdt` (8.8.12)
#[test]
fn a_trun_of_no_samples_ahead_of_the_first_run_keeps_the_tfdt() {
    let init = init(&[1], &[trex(1, 1, 40, 10, 0)]);
    let boxes = [
        tfhd(1, DEFAULT_BASE_IS_MOOF, &[]),
        tfdt(500),
        trun(0, 0, 0, &[]),
        trun(0, DATA_OFFSET, 2, &[600]),
    ];
    let file = [init, moof(&[traf(&boxes)]), room(10_000)].concat();
    let times: Vec<u64> = samples_of(&file, 1).iter().map(|s| s.decode_time).collect();
    assert_eq!(times, [500, 540]);
}

/// PCM whose first samples lie in the `moov`, a sample a PCM frame as
/// ffmpeg's QuickTime muxer writes them, and whose fragments hold a sample a
/// packet. The track stays one that is packed by chunks: the mux cuts PCM
/// into blocks of 40 ms, and writes no block a sample
#[test]
fn pcm_in_the_moov_and_in_fragments_stays_packed_by_chunks() {
    use super::entry::MatroskaEntry;

    let pcm = pcm_sound_entry(b"sowt", 16, &[]);
    let own: Vec<Mp4Sample> = (0..4800u32)
        .map(|n| Mp4Sample::new(&[n as u8, 1], 1))
        .collect();
    let mut track = Mp4Track::new(1, b"soun", pcm, 48000, own);
    track.constant_size = true;
    track.chunk_sizes = vec![1024];
    let mut file = Mp4File::new(vec![track]);
    file.moov_first = true;
    file.movie_boxes = vec![mp4_mvex(&[1])];
    let run = Mp4Run {
        track_id: 1,
        decode_time: None,
        samples: (0..4).map(|n| Mp4Sample::new(&[n; 2048], 1024)).collect(),
    };
    let bytes = with_fragments(&file.bytes(), &[vec![run]]);
    let movie = read(&bytes);
    let track = movie.track(1).unwrap();
    let entry = MatroskaEntry::read(&movie, track, &mut Cursor::new(&bytes)).unwrap();
    let clock = TrackClock::of(track, movie.timescale, entry.packing).unwrap();
    let blocks = clock
        .blocks_cut_to(Move::default(), std::time::Duration::from_millis(40))
        .count();
    // 100 ms in the `moov` and 85 ms in the fragment
    assert_eq!(entry.packing, Packing::SizedChunks { frame_bytes: 4 });
    assert!(blocks < 20, "{blocks} blocks");
}

/// Fragments after tables of `moov` that disagree refuse the track by
/// name (the plan, "Refused by name")
#[test]
fn fragments_after_tables_that_disagree_refuse_the_track() {
    let mut own = track(1, vec![Mp4Sample::new(b"a", 10), Mp4Sample::new(b"bb", 10)]);
    // durations for one sample of the two
    let stts = [1u32, 1, 10].map(u32::to_be_bytes);
    own.table_boxes = vec![mp4_full_box(b"stts", 0, 0, stts.as_flattened())];
    let mut file = Mp4File::new(vec![own]);
    file.moov_first = true;
    file.movie_boxes = vec![mp4_mvex(&[1])];
    let flat = file.bytes();
    let flat_track = read(&flat);
    let flat_track = flat_track.track(1).unwrap();
    assert!(flat_track.tables.mismatch().is_some() && flat_track.refusal.is_none());
    let run = Mp4Run {
        track_id: 1,
        decode_time: None,
        samples: vec![Mp4Sample::new(b"ccc", 10)],
    };
    let fragmented = with_fragments(&flat, &[vec![run]]);
    let movie = read(&fragmented);
    assert_eq!(
        movie.track(1).unwrap().refusal,
        Some(Refusal::FragmentsAfterMismatch)
    );
}

/// A track the reader refuses whose `traf` lies ahead of another
/// track's in one `moof`: the other track still gets its samples
#[test]
fn the_traf_of_a_refused_track_leaves_the_other_tracks_their_samples() {
    let init = init(&[1, 2], &[trex(1, 2, 40, 10, 0), trex(2, 1, 40, 10, 0)]);
    let of = |id: u32| {
        traf(&[
            tfhd(id, DEFAULT_BASE_IS_MOOF, &[]),
            trun(0, DATA_OFFSET, 2, &[600]),
        ])
    };
    // track 1 names description 2, and is refused at its first fragment
    let file = [
        init,
        moof(&[of(1), of(2)]),
        moof(&[of(1), of(2)]),
        room(10_000),
    ]
    .concat();
    let movie = read(&file);
    assert!(movie.track(1).unwrap().refusal.is_some());
    assert_eq!(movie.track(2).unwrap().tables.count(), 4);
}
