//! What the reader makes of a fragmented file: the samples of each `moof`
//! after those of the `moov`, each with the values that `trex`, `tfhd` and
//! `trun` give it, at the bytes and the time the boxes state (ISO/IEC
//! 14496-12, 8.8)

use std::io::Cursor;

use super::clock::{Move, Packing, TrackClock};
use super::movie::{Movie, Refusal};
use super::sample_tables::Sample;
use crate::testing::{
    Mp4Edit, Mp4File, Mp4Run, Mp4Sample, Mp4Track, hvcc, mp4_box, mp4_full_box, mp4_mvex,
    visual_entry, with_fragments,
};

/// The flags of a `tfhd`
pub(super) const BASE_DATA_OFFSET: u32 = 0x1;
pub(super) const SAMPLE_DESCRIPTION_INDEX: u32 = 0x2;
pub(super) const DEFAULT_DURATION: u32 = 0x8;
pub(super) const DEFAULT_SIZE: u32 = 0x10;
pub(super) const DEFAULT_FLAGS: u32 = 0x20;
pub(super) const DEFAULT_BASE_IS_MOOF: u32 = 0x2_0000;

/// The flags of a `trun`
pub(super) const DATA_OFFSET: u32 = 0x1;
pub(super) const FIRST_SAMPLE_FLAGS: u32 = 0x4;
pub(super) const SAMPLE_DURATION: u32 = 0x100;
pub(super) const SAMPLE_SIZE: u32 = 0x200;
pub(super) const SAMPLE_FLAGS: u32 = 0x400;
pub(super) const SAMPLE_COMPOSITION_OFFSET: u32 = 0x800;

/// Sample flags: one that is no sync sample, and one that depends on
/// another
pub(super) const NOT_SYNC: u32 = 0x1_0000;
pub(super) const DEPENDS_ON_ANOTHER: u32 = 0x0100_0000;

pub(super) fn read(file: &[u8]) -> Movie {
    Movie::read(&mut Cursor::new(file)).unwrap()
}

/// A video track keyed `track_id` at 1000 ticks a second, with `samples`
/// in its own tables
pub(super) fn track(track_id: u32, samples: Vec<Mp4Sample>) -> Mp4Track {
    let entry = visual_entry(b"hvc1", 64, 48, &[mp4_box(b"hvcC", &hvcc(&[]))]);

    Mp4Track::new(track_id, b"vide", entry, 1000, samples)
}

/// A file of the tracks keyed `track_ids`, none with a sample of its own,
/// and an `mvex` of `trexes`
pub(super) fn init(track_ids: &[u32], trexes: &[Vec<u8>]) -> Vec<u8> {
    let tracks = track_ids.iter().map(|id| track(*id, Vec::new()));
    let mut file = Mp4File::new(tracks.collect());
    file.moov_first = true;
    file.movie_boxes = vec![mp4_box(b"mvex", &trexes.concat())];

    file.bytes()
}

/// A `trex` of `track_id`: its sample description, and the duration, the
/// size and the flags of a sample
pub(super) fn trex(
    track_id: u32,
    description: u32,
    duration: u32,
    size: u32,
    flags: u32,
) -> Vec<u8> {
    let fields = [track_id, description, duration, size, flags].map(u32::to_be_bytes);

    mp4_full_box(b"trex", 0, 0, fields.as_flattened())
}

/// A `tfhd` of `track_id` with `flags`, and `fields` behind the track_ID
pub(super) fn tfhd(track_id: u32, flags: u32, fields: &[u8]) -> Vec<u8> {
    mp4_full_box(
        b"tfhd",
        0,
        flags,
        &[&track_id.to_be_bytes(), fields].concat(),
    )
}

pub(super) fn tfdt(decode_time: u32) -> Vec<u8> {
    mp4_full_box(b"tfdt", 0, 0, &decode_time.to_be_bytes())
}

/// A `tfdt` of version 1, whose time takes 64 bits
pub(super) fn tfdt64(decode_time: u64) -> Vec<u8> {
    mp4_full_box(b"tfdt", 1, 0, &decode_time.to_be_bytes())
}

/// A `trun` of `version` with `flags`: `count` samples, then `fields`
pub(super) fn trun(version: u8, flags: u32, count: u32, fields: &[u32]) -> Vec<u8> {
    let fields: Vec<u8> = fields
        .iter()
        .flat_map(|field| field.to_be_bytes())
        .collect();

    mp4_full_box(
        b"trun",
        version,
        flags,
        &[&count.to_be_bytes()[..], &fields].concat(),
    )
}

pub(super) fn traf(boxes: &[Vec<u8>]) -> Vec<u8> {
    mp4_box(b"traf", &boxes.concat())
}

pub(super) fn moof(trafs: &[Vec<u8>]) -> Vec<u8> {
    let mfhd = mp4_full_box(b"mfhd", 0, 0, &[0, 0, 0, 1]);

    mp4_box(b"moof", &[mfhd, trafs.concat()].concat())
}

/// An `mdat` of `bytes` bytes, which the samples of a test's fragments lie
/// in. A run's samples are bounded by the file's end
pub(super) fn room(bytes: usize) -> Vec<u8> {
    mp4_box(b"mdat", &vec![0; bytes])
}

/// The samples the reader gives the track keyed `track_id` of `file`
pub(super) fn samples_of(file: &[u8], track_id: u32) -> Vec<Sample> {
    let movie = read(file);

    movie.track(track_id).unwrap().tables.samples().collect()
}

/// Where each sample starts, its size, when it decodes, how long it lasts
/// and whether it is a sync sample
fn told(samples: &[Sample]) -> Vec<(u64, u32, u64, u32, bool)> {
    let told = |s: &Sample| (s.offset, s.size, s.decode_time, s.duration, s.sync);

    samples.iter().map(told).collect()
}

/// A file may hold its first samples in the tables of its `moov`. The
/// samples of each `moof` follow them, in the order of the file, each
/// fragment's first where the samples ahead of it end
#[test]
fn the_samples_of_a_fragment_follow_those_of_the_moov() {
    let own = vec![Mp4Sample::new(b"own1", 40), Mp4Sample::new(b"own22", 40)];
    let mut file = Mp4File::new(vec![track(1, own)]);
    file.moov_first = true;
    file.movie_boxes = vec![mp4_mvex(&[1])];
    let flat = file.bytes();
    let own_at = samples_of(&flat, 1)[0].offset;

    let mut not_sync = Mp4Sample::new(b"second", 50);
    not_sync.sync = false;
    let run = |samples: Vec<Mp4Sample>| Mp4Run {
        track_id: 1,
        decode_time: None,
        samples,
    };
    let first = vec![run(vec![Mp4Sample::new(b"first", 30), not_sync])];
    let second = vec![run(vec![Mp4Sample::new(b"third", 20)])];
    let fragmented = with_fragments(&flat, &[first, second]);

    let at = |bytes: &[u8]| {
        let found = fragmented
            .windows(bytes.len())
            .position(|window| window == bytes);
        found.unwrap() as u64
    };
    assert_eq!(
        told(&samples_of(&fragmented, 1)),
        [
            (own_at, 4, 0, 40, true),
            (own_at + 4, 5, 40, 40, true),
            (at(b"first"), 5, 80, 30, true),
            (at(b"second"), 6, 110, 50, false),
            (at(b"third"), 5, 160, 20, true),
        ]
    );
    let movie = read(&fragmented);
    assert!(movie.fragmented && !movie.ends_inside_a_fragment);
    assert!(!read(&flat[..]).ends_inside_a_fragment);
}

/// A sample takes the value its `trun` states for it. Without one it takes
/// the `tfhd`'s default, and without that the `trex`'s (ISO/IEC 14496-12,
/// 8.8.3, 8.8.7, 8.8.8). The `trun` may state the first sample's flags
/// apart. A sample is a sync sample unless its flags say that it is none,
/// or that it depends on another
#[test]
fn a_sample_takes_its_values_from_the_trun_then_the_tfhd_then_the_trex() {
    let init = init(&[1], &[trex(1, 1, 40, 100, NOT_SYNC)]);
    let moof_at = init.len() as u64;
    let of_file = |traf: Vec<u8>| {
        let file = [init.clone(), moof(&[traf]), room(10_000)].concat();
        told(&samples_of(&file, 1))
    };

    // the `trex` alone: every sample lasts 40 ticks, takes 100 bytes and is
    // no sync sample. The first sample's own flags make it one
    let by_trex = traf(&[
        tfhd(1, DEFAULT_BASE_IS_MOOF, &[]),
        trun(0, DATA_OFFSET | FIRST_SAMPLE_FLAGS, 3, &[500, 0]),
    ]);
    let at = moof_at + 500;
    assert_eq!(
        of_file(by_trex),
        [
            (at, 100, 0, 40, true),
            (at + 100, 100, 40, 40, false),
            (at + 200, 100, 80, 40, false),
        ]
    );

    // the `tfhd` over the `trex`: 25 ticks, 7 bytes, sync samples
    let defaults = [25u32, 7, 0].map(u32::to_be_bytes);
    let by_tfhd = traf(&[
        tfhd(
            1,
            DEFAULT_BASE_IS_MOOF | DEFAULT_DURATION | DEFAULT_SIZE | DEFAULT_FLAGS,
            defaults.as_flattened(),
        ),
        trun(0, DATA_OFFSET, 2, &[500]),
    ]);
    assert_eq!(
        of_file(by_tfhd),
        [(at, 7, 0, 25, true), (at + 7, 7, 25, 25, true)]
    );

    // the `trun` over both, a field a sample: the duration, the size, the
    // flags. A sample that depends on another is no sync sample
    let each = SAMPLE_DURATION | SAMPLE_SIZE | SAMPLE_FLAGS;
    let fields = [500, 10, 3, 0, 20, 4, DEPENDS_ON_ANOTHER, 30, 5, NOT_SYNC];
    let by_trun = traf(&[
        tfhd(1, DEFAULT_BASE_IS_MOOF, &[]),
        trun(0, DATA_OFFSET | each, 3, &fields),
    ]);
    assert_eq!(
        of_file(by_trun),
        [
            (at, 3, 0, 10, true),
            (at + 3, 4, 10, 20, false),
            (at + 7, 5, 30, 30, false),
        ]
    );
}

/// A run's bytes are counted from the `tfhd`'s base data offset. Without
/// one they are counted from the `moof`'s start, where the `tfhd` says so
/// or the `traf` is the `moof`'s first, and else from where the `traf`
/// before ended. A `trun` adds its own offset, which is signed, and one
/// without an offset follows the run before it (ISO/IEC 14496-12, 8.8.7,
/// 8.8.8)
#[test]
fn a_runs_bytes_start_where_the_tfhd_and_the_trun_say() {
    let size = [10u32.to_be_bytes()];
    let sized = |flags: u32, fields: &[u8]| {
        tfhd(
            1,
            flags | DEFAULT_SIZE,
            &[fields, size.as_flattened()].concat(),
        )
    };
    let init = init(&[1, 2], &[trex(1, 1, 40, 0, 0), trex(2, 1, 40, 10, 0)]);
    let moof_at = init.len() as u64;
    let starts = |trafs: &[Vec<u8>], track_id: u32| -> Vec<u64> {
        let file = [init.clone(), moof(trafs), room(10_000)].concat();
        let samples = samples_of(&file, track_id);
        samples.iter().map(|sample| sample.offset).collect()
    };

    // a base, and two runs: the first 16 bytes ahead of the base, the
    // second after the first
    let based = traf(&[
        sized(BASE_DATA_OFFSET, &9000u64.to_be_bytes()),
        trun(0, DATA_OFFSET, 2, &[(-16i32) as u32]),
        trun(0, 0, 1, &[]),
    ]);
    assert_eq!(starts(&[based], 1), [8984, 8994, 9004]);

    // the first `traf` of a `moof` counts from the `moof`, said or not
    for flags in [DEFAULT_BASE_IS_MOOF, 0] {
        let first = traf(&[sized(flags, &[]), trun(0, DATA_OFFSET, 2, &[300])]);
        assert_eq!(starts(&[first], 1), [moof_at + 300, moof_at + 310]);
    }

    // a second `traf` counts from the end of the first, or from the `moof`
    // where its `tfhd` says so
    let first = traf(&[sized(0, &[]), trun(0, DATA_OFFSET, 2, &[300])]);
    let after = traf(&[tfhd(2, 0, &[]), trun(0, DATA_OFFSET, 1, &[4])]);
    assert_eq!(starts(&[first.clone(), after], 2), [moof_at + 324]);
    let from_moof = traf(&[
        tfhd(2, DEFAULT_BASE_IS_MOOF, &[]),
        trun(0, DATA_OFFSET, 1, &[4]),
    ]);
    assert_eq!(starts(&[first.clone(), from_moof], 2), [moof_at + 4]);

    // a `traf` of a track the file does not have is passed over, and the
    // next counts from its end. It counts from the end of the first, at
    // 320: its run of three samples starts 1000 bytes on
    let of_no_track = traf(&[
        tfhd(9, DEFAULT_SIZE, size.as_flattened()),
        trun(0, DATA_OFFSET, 3, &[1000]),
    ]);
    let after = traf(&[tfhd(2, 0, &[]), trun(0, 0, 1, &[])]);
    assert_eq!(starts(&[first, of_no_track, after], 2), [moof_at + 1350]);
}

/// A fragment's first sample decodes at its `tfdt` (ISO/IEC 14496-12,
/// 8.8.12). So a track may start late, and time may pass between two of
/// its fragments. Without a `tfdt` a fragment follows the samples ahead
/// of it. The reader finds a sample by its number at the same time
#[test]
fn a_fragment_decodes_from_its_tfdt() {
    let init = init(&[1, 2], &[trex(1, 1, 40, 10, 0), trex(2, 1, 40, 10, 0)]);
    let of = |track_id: u32, time: Option<u32>| {
        let mut boxes = vec![tfhd(track_id, DEFAULT_BASE_IS_MOOF, &[])];
        boxes.extend(time.map(tfdt));
        boxes.push(trun(0, DATA_OFFSET, 2, &[600]));
        moof(&[traf(&boxes)])
    };
    let file = [
        init.clone(),
        of(1, Some(500)),
        of(2, Some(0)),
        of(1, None),
        of(1, Some(1000)),
        room(10_000),
    ]
    .concat();
    let times = |track_id: u32| -> Vec<u64> {
        let samples = samples_of(&file, track_id);
        samples.iter().map(|sample| sample.decode_time).collect()
    };
    assert_eq!(times(1), [500, 540, 580, 620, 1000, 1040]);
    assert_eq!(times(2), [0, 40]);

    let movie = read(&file);
    let track = movie.track(1).unwrap();
    let all: Vec<Sample> = track.tables.samples().collect();
    for from in 0..=6 {
        let rest: Vec<Sample> = track.tables.samples_from(from).collect();
        assert_eq!(rest, all[from as usize..], "from {from}");
    }

    // the track starts where its first `tfdt` puts it
    let clock = TrackClock::of(track, movie.timescale, Packing::Samples).unwrap();
    assert_eq!(clock.start(), Some(500_000_000));
    let blocks: Vec<i64> = (clock.blocks(Move::default()))
        .map(|block| block.time / 1_000_000)
        .collect();
    assert_eq!(blocks, [500, 540, 580, 620, 1000, 1040]);
}

/// A `tfdt` that lies before the end of the track's samples so far gives
/// frames twice, or out of order. The track is refused by name, and the
/// file's other tracks are read
#[test]
fn a_fragment_that_starts_before_the_one_ahead_of_it_ends_refuses_its_track() {
    let init = init(&[1, 2], &[trex(1, 1, 40, 10, 0), trex(2, 1, 40, 10, 0)]);
    let of = |track_id: u32, time: u32| {
        let boxes = [
            tfhd(track_id, DEFAULT_BASE_IS_MOOF, &[]),
            tfdt(time),
            trun(0, DATA_OFFSET, 2, &[600]),
        ];
        moof(&[traf(&boxes)])
    };
    let file = [init, of(1, 0), of(2, 0), of(1, 79), of(2, 80), room(10_000)].concat();
    let movie = read(&file);

    // the track is refused with the samples it had
    let refused = movie.track(1).unwrap();
    assert_eq!(refused.refusal, Some(Refusal::FragmentOverlap));
    assert_eq!(refused.tables.count(), 2);
    let other = movie.track(2).unwrap();
    assert_eq!((other.refusal, other.tables.count()), (None, 4));
}

/// A composition offset is signed in a `trun` of either version, as
/// mkvmerge and ffmpeg read it (`r_qtmp4.cpp:897`; `mov.c:6037-6039`), and
/// as the reader reads a `ctts`
#[test]
fn a_composition_offset_is_signed_in_either_version() {
    let init = init(&[1], &[trex(1, 1, 40, 10, 0)]);
    for version in [0, 1] {
        let offsets = [600, 80, (-40i32) as u32, 0];
        let boxes = [
            tfhd(1, DEFAULT_BASE_IS_MOOF, &[]),
            trun(
                version,
                DATA_OFFSET | SAMPLE_COMPOSITION_OFFSET,
                3,
                &offsets,
            ),
        ];
        let file = [init.clone(), moof(&[traf(&boxes)]), room(10_000)].concat();
        let read: Vec<i32> = (samples_of(&file, 1).iter())
            .map(|sample| sample.composition_offset)
            .collect();
        assert_eq!(read, [80, -40, 0], "version {version}");
    }
}

/// A `tfhd`, or else the `trex`, names the sample description of a
/// fragment's samples. The reader reads a track's first description, so a
/// track with a fragment of another is refused by name
#[test]
fn a_fragment_of_another_sample_description_refuses_its_track() {
    let refusal_of = |trex_names: u32, tfhd_names: Option<u32>| {
        let init = init(&[1], &[trex(1, trex_names, 40, 10, 0)]);
        let named = tfhd_names.map(u32::to_be_bytes);
        let flags = if named.is_some() {
            SAMPLE_DESCRIPTION_INDEX
        } else {
            0
        };
        let boxes = [
            tfhd(
                1,
                DEFAULT_BASE_IS_MOOF | flags,
                named.as_slice().as_flattened(),
            ),
            trun(0, DATA_OFFSET, 2, &[600]),
        ];
        let file = [init, moof(&[traf(&boxes)]), room(10_000)].concat();
        read(&file).track(1).unwrap().refusal
    };

    assert_eq!(refusal_of(1, None), None);
    assert_eq!(refusal_of(2, Some(1)), None);
    assert_eq!(refusal_of(2, None), Some(Refusal::FragmentDescription(2)));
    assert_eq!(
        refusal_of(1, Some(3)),
        Some(Refusal::FragmentDescription(3))
    );
}

/// A recorder writes fragments so that a file it could not finish still
/// plays. A `moof` that is cut short, or one whose boxes do not read, ends
/// the tracks at the fragment before it, and the reader says so
#[test]
fn a_file_that_ends_inside_a_moof_keeps_the_fragments_before_it() {
    // the samples lie ahead of the fragments, so that the file ends with a
    // `moof`
    let init = [init(&[1], &[trex(1, 1, 40, 10, 0)]), room(10_000)].concat();
    let back = (-5000i32) as u32;
    let whole = |count: u32| {
        let boxes = [
            tfhd(1, DEFAULT_BASE_IS_MOOF, &[]),
            trun(0, DATA_OFFSET, count, &[back]),
        ];
        moof(&[traf(&boxes)])
    };
    let file = [init.clone(), whole(2), whole(3)].concat();
    assert_eq!(read(&file).track(1).unwrap().tables.count(), 5);

    // cut inside the second `moof`
    let cut = read(&file[..file.len() - 5]);
    assert_eq!(cut.track(1).unwrap().tables.count(), 2);
    assert!(cut.ends_inside_a_fragment);

    // a file that ends inside another box loses no fragment: ffmpeg ends a
    // fragmented file with an `mfra`
    let with_index = [file.clone(), mp4_box(b"mfra", &[0; 40])].concat();
    let cut = read(&with_index[..with_index.len() - 5]);
    assert_eq!(cut.track(1).unwrap().tables.count(), 5);
    assert!(!cut.ends_inside_a_fragment);

    // a `trun` that states a duration for each of 3 samples and holds one
    let short = [
        tfhd(1, DEFAULT_BASE_IS_MOOF, &[]),
        trun(0, DATA_OFFSET | SAMPLE_DURATION, 3, &[back, 40]),
    ];
    let broken = read(&[init, whole(2), moof(&[traf(&short)]), whole(1)].concat());
    assert_eq!(broken.track(1).unwrap().tables.count(), 2);
    assert!(broken.ends_inside_a_fragment);
}

/// PCM samples are all of one size, and such a track's blocks are its
/// chunks. A run of a fragment is a chunk: its bytes lie together, and it
/// decodes at its own time
#[test]
fn a_run_of_samples_of_one_size_is_a_chunk() {
    let init = init(&[1], &[trex(1, 1, 1, 4, 0)]);
    let of = |time: u32, count: u32| {
        let boxes = [
            tfhd(1, DEFAULT_BASE_IS_MOOF, &[]),
            tfdt(time),
            trun(0, DATA_OFFSET, count, &[600]),
        ];
        moof(&[traf(&boxes)])
    };
    let first_at = init.len() as u64;
    let first = of(0, 100);
    let second_at = first_at + first.len() as u64;
    let movie = read(&[init, first, of(250, 50), room(10_000)].concat());
    let tables = &movie.track(1).unwrap().tables;

    assert_eq!((tables.count(), tables.constant_size()), (150, Some(4)));
    let chunks: Vec<(u64, u32, u64, u64, u64)> = (tables.chunks())
        .map(|chunk| {
            (
                chunk.offset,
                chunk.samples,
                chunk.size,
                chunk.decode_time,
                chunk.duration,
            )
        })
        .collect();
    assert_eq!(
        chunks,
        [
            (first_at + 600, 100, 400, 0, 100),
            (second_at + 600, 50, 200, 250, 50),
        ]
    );
}

/// A `trun` that states no field of its samples counts them in a number
/// that nothing in the box bounds. Such samples name no more bytes than
/// the file holds, over all of a track's runs: a forged file may name the
/// same bytes in each. So they cost no more than the file is long,
/// whatever follows them, in one `moof` or over several
#[test]
fn the_samples_that_state_no_field_name_no_more_bytes_than_the_file_holds() {
    let init = init(&[1, 2], &[trex(1, 1, 40, 10, 0), trex(2, 1, 40, 10, 0)]);
    let forged = |track_id: u32| {
        let run = trun(0, DATA_OFFSET, u32::MAX, &[0]);
        let boxes = [
            vec![tfhd(track_id, DEFAULT_BASE_IS_MOOF, &[])],
            vec![run; 10],
        ];
        traf(&boxes.concat())
    };
    // a sample of another size, and one that is no sync sample: each makes
    // a list of what was one value for all
    let odd = traf(&[
        tfhd(1, DEFAULT_BASE_IS_MOOF, &[]),
        trun(
            0,
            DATA_OFFSET | SAMPLE_SIZE | SAMPLE_FLAGS,
            1,
            &[0, 3, NOT_SYNC],
        ),
    ]);
    // in one `moof` and over two
    let mut trafs = vec![forged(1); 25];
    trafs.extend(vec![forged(2); 50]);
    trafs.push(odd);
    let file = [
        init,
        moof(&vec![forged(1); 25]),
        moof(&trafs),
        room(1 << 20),
    ]
    .concat();

    let movie = read(&file);
    for track_id in [1, 2] {
        let tables = &movie.track(track_id).unwrap().tables;
        let named = u64::from(tables.count()) * 10;
        assert!(named <= file.len() as u64 + 10, "track {track_id}: {named}");
        assert!(tables.count() > 100_000, "track {track_id}");
    }
    let listed = movie.track(1).unwrap().tables.samples().last().unwrap();
    assert_eq!((listed.size, listed.sync), (3, false));
}

/// A `tfdt` is the time of its fragment's first sample (ISO/IEC 14496-12,
/// 8.8.12). A fragment without a sample has none, so its `tfdt` moves
/// nothing and refuses nothing, whatever it says
#[test]
fn the_tfdt_of_a_fragment_without_a_sample_says_nothing() {
    let init = init(&[1], &[trex(1, 1, 40, 10, 0)]);
    let of = |time: Option<u32>, count: u32| {
        let mut boxes = vec![tfhd(1, DEFAULT_BASE_IS_MOOF, &[])];
        boxes.extend(time.map(tfdt));
        boxes.push(trun(0, DATA_OFFSET, count, &[600]));
        moof(&[traf(&boxes)])
    };
    // 80 ticks of samples, an empty fragment "at" 10 and one "at" 900,
    // then a fragment that follows the samples
    let file = [
        init,
        of(Some(0), 2),
        of(Some(10), 0),
        of(Some(900), 0),
        of(None, 1),
        room(10_000),
    ]
    .concat();
    let movie = read(&file);
    let track = movie.track(1).unwrap();
    assert_eq!(track.refusal, None);
    let times: Vec<u64> = (track.tables.samples())
        .map(|sample| sample.decode_time)
        .collect();
    assert_eq!(times, [0, 40, 80]);
}

/// A run's bytes cannot start before the file does. A `moof` that says so
/// does not read, and the tracks end with the fragment before it
#[test]
fn a_run_that_starts_before_the_file_makes_its_moof_unreadable() {
    let init = init(&[1], &[trex(1, 1, 40, 10, 0)]);
    let of = |base: u64, offset: i32| {
        let boxes = [
            tfhd(1, BASE_DATA_OFFSET, &base.to_be_bytes()),
            trun(0, DATA_OFFSET, 2, &[offset as u32]),
        ];
        moof(&[traf(&boxes)])
    };
    let movie = read(&[init, of(2000, 0), of(100, -101), room(10_000)].concat());

    assert_eq!(movie.track(1).unwrap().tables.count(), 2);
    assert!(movie.ends_inside_a_fragment);
}

/// The edit list of a fragmented track is its `moov`'s, read as a flat
/// file's. ffmpeg writes one with `delay_moov`: an empty edit that starts
/// the track late, and a media edit of duration 0, which plays the media to
/// its end
#[test]
fn a_fragmented_track_plays_by_the_edit_list_of_its_moov() {
    let mut late = track(1, Vec::new());
    late.edits = Some(vec![Mp4Edit::new(100, -1), Mp4Edit::new(0, 0)]);
    let mut file = Mp4File::new(vec![late]);
    file.moov_first = true;
    file.movie_boxes = vec![mp4_mvex(&[1])];
    let run = Mp4Run {
        track_id: 1,
        decode_time: None,
        samples: vec![Mp4Sample::new(b"one", 40), Mp4Sample::new(b"two", 40)],
    };
    let bytes = with_fragments(&file.bytes(), &[vec![run]]);

    let movie = read(&bytes);
    let track = movie.track(1).unwrap();
    assert_eq!(track.refusal, None);
    let clock = TrackClock::of(track, movie.timescale, Packing::Samples).unwrap();
    let times: Vec<i64> = (clock.blocks(Move::default()))
        .map(|block| block.time / 1_000_000)
        .collect();
    assert_eq!(times, [100, 140]);
}

/// A file is fragmented when its `moov` has an `mvex`, and when it holds a
/// `moof`. Either says so alone
#[test]
fn a_file_is_fragmented_by_its_mvex_or_by_a_moof() {
    let flat = Mp4File::new(vec![track(1, vec![Mp4Sample::new(b"own", 40)])]);
    assert!(!read(&flat.bytes()).fragmented);

    let mut with_mvex = flat.clone();
    with_mvex.movie_boxes = vec![mp4_mvex(&[1])];
    assert!(read(&with_mvex.bytes()).fragmented);

    let fragment = moof(&[traf(&[
        tfhd(1, DEFAULT_BASE_IS_MOOF | DEFAULT_SIZE, &4u32.to_be_bytes()),
        trun(0, DATA_OFFSET, 1, &[600]),
    ])]);
    let with_moof = [flat.bytes(), fragment, room(10_000)].concat();
    let movie = read(&with_moof);
    assert!(movie.fragmented);
    assert_eq!(movie.track(1).unwrap().tables.count(), 2);
}
