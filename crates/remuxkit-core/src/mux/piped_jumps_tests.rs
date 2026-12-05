//! The jumps of a program stream's clock, closed by one length for the
//! file: the shortest of the tracks' own steps. A track's own step is the
//! time of its first packet after the jump, less the end of its last packet
//! before it. Each expected time is worked out by hand from the times the
//! test gives

use std::time::Duration;

use muxkit::ebml::write_uint;
use muxkit::{TrackEntry, id};

use super::piped_clock::{ClockJumps, HELD_PAST_A_JUMP, MovedBack};
use super::piped_steps_back::StepBack;
use super::{MuxError, PipedClock};

/// `millis` milliseconds
fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// An entry of a track of `track_type`, 1 for video and 2 for audio (RFC
/// 9559, 5.1.4.1.3), whose frames last `frame`, where it is given
fn entry_of(track_type: u64, frame: Option<Duration>) -> TrackEntry {
    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_TYPE, track_type);
    let mut entry = TrackEntry::from_source(&data).unwrap();
    entry.set_default_duration(frame);

    entry
}

/// A picture of 25 frames a second, AC-3 at 48 kHz (1536 samples, 32 ms)
/// and MPEG audio layer II at 48 kHz (1152 samples, 24 ms)
fn picture_ac3_and_mp2() -> [TrackEntry; 3] {
    [
        entry_of(1, Some(ms(40))),
        entry_of(2, Some(ms(32))),
        entry_of(2, Some(ms(24))),
    ]
}

/// The jumps of a program stream of `entries`, whose times are not moved
fn program_stream(entries: &[TrackEntry]) -> ClockJumps {
    ClockJumps::new(PipedClock::ProgramStream, entries, 0)
}

/// Takes the packets of the track at `place`, `count` of them a `frame`
/// apart from `first`, in milliseconds. Gives how far each is moved back
fn record(
    jumps: &mut ClockJumps,
    place: usize,
    (first, frame, count): (u64, u64, u64),
) -> Result<Vec<MovedBack>, MuxError> {
    let mut times = (0..count).map(|nth| ms(first + nth * frame));

    times.try_fold(Vec::new(), |mut moved, time| {
        moved.push(jumps.place_packet(place, time, "x")?);
        Ok(moved)
    })
}

/// Where the output has the packet at `time` that `moved` moves back
fn lands(jumps: &ClockJumps, time: u64, moved: MovedBack) -> Duration {
    ms(time) - jumps.moved_back(moved)
}

/// Takes the packets of each run of `runs`, merged in the order of their
/// times, as ffmpeg's stream of a program stream gives them. A run is the
/// track's place, then `count` packets a `frame` apart from `first`, in
/// milliseconds. Gives each track's packets: each one's time and how far it
/// is moved back
fn record_in_order(
    jumps: &mut ClockJumps,
    runs: &[(usize, u64, u64, u64)],
) -> Vec<Vec<(u64, MovedBack)>> {
    let mut packets: Vec<(u64, usize)> = (runs.iter())
        .flat_map(|&(place, first, frame, count)| {
            (0..count).map(move |nth| (first + nth * frame, place))
        })
        .collect();
    packets.sort();
    let tracks = runs
        .iter()
        .map(|run| run.0)
        .max()
        .map_or(0, |last| last + 1);

    record_each(jumps, tracks, &packets)
}

/// Takes `packets`, each a time in milliseconds and a track's place, in
/// their order. Gives each of the `tracks` tracks' packets: each one's
/// time and how far it is moved back
fn record_each(
    jumps: &mut ClockJumps,
    tracks: usize,
    packets: &[(u64, usize)],
) -> Vec<Vec<(u64, MovedBack)>> {
    let mut placed = vec![Vec::new(); tracks];
    for &(time, place) in packets {
        let moved = jumps.place_packet(place, ms(time), "x").unwrap();
        placed[place].push((time, moved));
    }

    placed
}

/// Where the output has each of `packets`
fn each_lands(jumps: &ClockJumps, packets: &[(u64, MovedBack)]) -> Vec<Duration> {
    let lands = |(time, moved): &(u64, MovedBack)| lands(jumps, *time, *moved);

    packets.iter().map(lands).collect()
}

/// The times of `packets`, which no jump moves
fn as_the_file_has_them(packets: &[(u64, MovedBack)]) -> Vec<Duration> {
    packets.iter().map(|(time, _)| ms(*time)).collect()
}

/// The sound drops out for 1.5 s, from its frame at 1,984 ms to its frame
/// at 3,500 ms. The picture runs on, and its latest picture lies at 3,480
/// ms when the sound comes back. The file's clock did not jump. The sound
/// keeps its gap, and each frame of it lies at its time in the file
#[test]
fn a_sound_dropout_beside_a_picture_that_runs_on_keeps_its_file_times() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);

    let placed = record_in_order(
        &mut jumps,
        &[(0, 0, 40, 150), (1, 0, 32, 63), (1, 3500, 32, 78)],
    );

    for track in &placed {
        assert_eq!(each_lands(&jumps, track), as_the_file_has_them(track));
    }
    assert_eq!(jumps.open_jump_at(), None);
    assert_eq!(jumps.take_warnings(&labels(), &[]), Vec::<String>::new());
}

/// A still picture every 3 s, beside sound that runs on. Each still lies at
/// its time in the file
#[test]
fn stills_3_s_apart_beside_sound_that_runs_on_keep_their_file_times() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);

    let placed = record_in_order(&mut jumps, &[(0, 0, 3000, 4), (1, 0, 32, 313)]);

    assert_eq!(
        each_lands(&jumps, &placed[0]),
        [ms(0), ms(3000), ms(6000), ms(9000)]
    );
    assert_eq!(
        each_lands(&jumps, &placed[1]),
        as_the_file_has_them(&placed[1])
    );
    assert_eq!(jumps.take_warnings(&labels(), &[]), Vec::<String>::new());
}

/// The sound drops out for 1.5 s from 2,016 ms, and comes back at 3,500 ms.
/// Then the file's clock jumps: the picture's last frame ends at 5,000 ms,
/// the sound's at 5,004 ms, and both go on at 15,000 ms. The gap is kept.
/// The jump closes by the sound's own step, 9,996 ms. Each track's first
/// packet after it lies at 5,004 ms, and the picture pauses 4 ms there
#[test]
fn a_jump_right_after_a_gap_in_one_track_closes_and_the_gap_stays() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);

    let placed = record_in_order(
        &mut jumps,
        &[
            (0, 0, 40, 125),
            (0, 15_000, 40, 25),
            (1, 0, 32, 63),
            (1, 3500, 32, 47),
            (1, 15_000, 32, 32),
        ],
    );
    jumps.close_open_jump();

    let sound = &placed[1];
    assert_eq!(lands(&jumps, 3500, sound[63].1), ms(3500));
    assert_eq!(lands(&jumps, 15_000, sound[110].1), ms(5004));
    assert_eq!(lands(&jumps, 15_000, placed[0][125].1), ms(5004));
    let warnings = jumps.take_warnings(&labels(), &[]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("jump 9.996 s ahead"), "{warnings:?}");
}

/// The picture's last frame ends at 5,000 ms, and the sound's at 5,120 ms.
/// The picture's first packet after the jump comes first, at 6,100 ms,
/// more than a second past the sound's latest. The sound's first packet
/// after the jump lies at 6,080 ms, less than a second past its own latest
/// at 5,088 ms. It is the sound's first after the jump all the same, and
/// its own step, 960 ms, closes the jump. Both tracks keep the 20 ms
/// between them that the file's times give them
#[test]
fn a_tracks_first_packet_after_a_jump_less_than_a_second_past_its_own_latest_takes_part() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record_in_order(&mut jumps, &[(0, 0, 40, 125), (1, 0, 32, 160)]);

    let placed = record_each(&mut jumps, 2, &[(6100, 0), (6080, 1), (6112, 1), (6140, 0)]);
    assert!(jumps.every_track_past_the_open_jump());
    jumps.close_open_jump();

    assert_eq!(lands(&jumps, 6100, placed[0][0].1), ms(5140));
    assert_eq!(lands(&jumps, 6080, placed[1][0].1), ms(5120));
}

/// The sound runs 600 ms longer than the picture: its latest lies at 5,600
/// ms and the picture's at 4,960 ms. Both go on at 6,200 ms. That is more
/// than a second past the picture's latest, and less past the sound's. No
/// jump opens. Each track keeps its gap, and lies at its time in the file
#[test]
fn a_step_of_little_more_than_a_second_past_one_tracks_latest_alone_opens_no_jump() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);

    let placed = record_in_order(
        &mut jumps,
        &[
            (0, 0, 40, 125),
            (0, 6200, 40, 25),
            (1, 0, 32, 176),
            (1, 6200, 32, 32),
        ],
    );

    for track in &placed {
        assert_eq!(each_lands(&jumps, track), as_the_file_has_them(track));
    }
    assert_eq!(jumps.open_jump_at(), None);
}

/// ffmpeg's read with `+genpts` can time the last picture ahead of a jump
/// by the pictures after it [measured]. That picture comes at 6,670 ms,
/// ahead of the sound's last frames at 1,408 to 1,472 ms, and opens the
/// jump. Those frames lie near the latest time ahead of the jump, 1,400
/// ms, and keep their times. The sound's first frame after the jump, at
/// 6,505 ms, follows its end at 1,504 ms: its own step closes the jump
#[test]
fn a_picture_timed_past_a_jump_ahead_of_the_sounds_last_frames_leaves_them_in_place() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record_in_order(&mut jumps, &[(0, 0, 40, 36), (1, 0, 32, 44)]);

    let order = [
        (6670, 0),
        (1408, 1),
        (1440, 1),
        (1472, 1),
        (6505, 1),
        (6537, 1),
        (6710, 0),
    ];
    let placed = record_each(&mut jumps, 2, &order);
    jumps.close_open_jump();

    assert_eq!(
        each_lands(&jumps, &placed[1][..3]),
        [ms(1408), ms(1440), ms(1472)]
    );
    assert_eq!(lands(&jumps, 6505, placed[1][3].1), ms(1504));
    assert_eq!(lands(&jumps, 6710, placed[0][1].1), ms(6710 - 5001));
}

/// The labels of three tracks
fn labels() -> Vec<String> {
    ["0", "1", "2"].map(str::to_owned).to_vec()
}

/// A part of 100 pictures, 4,000 ms. Its AC-3 lasts 4,128 ms and its MPEG
/// audio 4,104 ms. A copy of the part follows with the clock 6 s later.
/// The own steps are 2,000, 1,872 and 1,896 ms. The AC-3's, the shortest,
/// closes the jump. So each track's first packet after the jump lies at
/// 6,000 less 1,872 ms: 4,128 ms. The AC-3 goes straight on. The picture
/// pauses 128 ms, and the MPEG audio 24 ms
#[test]
fn the_track_that_ends_last_closes_a_jump_and_the_others_pause_at_the_join() {
    let mut jumps = program_stream(&picture_ac3_and_mp2());
    record(&mut jumps, 0, (0, 40, 100)).unwrap();
    record(&mut jumps, 1, (0, 32, 129)).unwrap();
    record(&mut jumps, 2, (0, 24, 171)).unwrap();

    let picture = record(&mut jumps, 0, (6000, 40, 3)).unwrap();
    assert_eq!(jumps.open_jump_at(), Some(ms(6000)));
    assert!(!jumps.every_track_past_the_open_jump());
    let ac3 = record(&mut jumps, 1, (6000, 32, 2)).unwrap();
    let mp2 = record(&mut jumps, 2, (6000, 24, 2)).unwrap();
    assert!(jumps.every_track_past_the_open_jump());
    jumps.close_open_jump();

    assert_eq!(jumps.open_jump_at(), None);
    assert_eq!(lands(&jumps, 6000, picture[0]), ms(4128));
    assert_eq!(lands(&jumps, 6080, picture[2]), ms(4208));
    assert_eq!(lands(&jumps, 6000, ac3[0]), ms(4128));
    assert_eq!(lands(&jumps, 6024, mp2[1]), ms(4152));
    let warnings = jumps.take_warnings(&labels(), &[]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    for said in [
        "jump 1.872 s ahead at 4.128 s",
        "Track 0 pauses 0.128 s",
        "Track 2 pauses 0.024 s",
    ] {
        assert!(warnings[0].contains(said), "{said}: {warnings:?}");
    }
}

/// The picture's last frame ends at 1,040 ms and the AC-3's at 1,024 ms.
/// The copy after the jump starts at 7,000 ms. The picture's own step,
/// 5,960 ms, is the shorter. The picture goes straight on at 1,040 ms, and
/// the sound pauses 16 ms there. Its first packet after the jump lies at
/// 7,000 less 5,960 ms, as the picture's does
#[test]
fn a_picture_longer_than_its_sound_closes_the_jump_and_the_sound_pauses() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record(&mut jumps, 0, (0, 40, 26)).unwrap();
    record(&mut jumps, 1, (0, 32, 32)).unwrap();

    let sound = record(&mut jumps, 1, (7000, 32, 1)).unwrap();
    let picture = record(&mut jumps, 0, (7000, 40, 1)).unwrap();
    jumps.close_open_jump();

    assert_eq!(lands(&jumps, 7000, picture[0]), ms(1040));
    assert_eq!(lands(&jumps, 7000, sound[0]), ms(1040));
    let warnings = jumps.take_warnings(&labels(), &[]);
    assert!(
        warnings[0].contains("Track 1 pauses 0.016 s"),
        "{warnings:?}"
    );
}

/// Each track keeps after the jump the spacing to the other tracks that
/// the file's times give it. The sound lies 5 ms ahead of the picture
/// before the jump, and so it does after it
#[test]
fn the_sync_after_a_jump_is_the_sync_before_it() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    let before = (
        record(&mut jumps, 0, (10, 40, 25)).unwrap(),
        record(&mut jumps, 1, (5, 32, 33)).unwrap(),
    );
    assert_eq!(before.0[0], MovedBack::By(Duration::ZERO));

    let picture = record(&mut jumps, 0, (9010, 40, 25)).unwrap();
    let sound = record(&mut jumps, 1, (9005, 32, 33)).unwrap();
    jumps.close_open_jump();

    let picture = lands(&jumps, 9010, picture[0]);
    let sound = lands(&jumps, 9005, sound[0]);
    assert_eq!(picture - sound, ms(5));
}

/// Two jumps: copies of a part start at 10,000 and 30,000 ms. The AC-3,
/// which ends last, closes each jump. The first length is 10,000 less
/// 1,024 ms, and the second 20,000 less 1,024 ms. They add up, so each
/// part follows the one ahead of it at the AC-3's end: 1,024 ms later
#[test]
fn two_jumps_each_close_by_their_own_length() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    for (nth, part) in [0, 10_000, 30_000].into_iter().enumerate() {
        let picture = record(&mut jumps, 0, (part, 40, 25)).unwrap();
        let sound = record(&mut jumps, 1, (part, 32, 32)).unwrap();
        jumps.close_open_jump();

        assert_eq!(lands(&jumps, part, picture[0]), ms(1024 * nth as u64));
        assert_eq!(lands(&jumps, part, sound[0]), ms(1024 * nth as u64));
    }

    assert_eq!(jumps.take_warnings(&labels(), &[]).len(), 2);
}

/// The MPEG audio ends at 500 ms, before the jump, and has no packet after
/// it. It takes no part in the length, which the picture's and the AC-3's
/// own steps give once the read holds no more. The picture's last frame
/// ends at 1,000 ms and the AC-3's at 1,024 ms
#[test]
fn a_track_that_ends_before_a_jump_takes_no_part_in_its_length() {
    let mut jumps = program_stream(&picture_ac3_and_mp2());
    record(&mut jumps, 0, (0, 40, 25)).unwrap();
    record(&mut jumps, 1, (0, 32, 32)).unwrap();
    record(&mut jumps, 2, (0, 25, 20)).unwrap();

    let picture = record(&mut jumps, 0, (8000, 40, 1)).unwrap();
    let ac3 = record(&mut jumps, 1, (8000, 32, 1)).unwrap();
    assert!(!jumps.every_track_past_the_open_jump());
    jumps.close_open_jump();

    assert_eq!(lands(&jumps, 8000, ac3[0]), ms(1024));
    assert_eq!(lands(&jumps, 8000, picture[0]), ms(1024));
}

/// A track that starts after the jump has no end ahead of it, and takes no
/// part in it. The read need not wait for it. It waits for a packet after
/// the first one of each track that takes part, here the picture's: a
/// picture shown ahead of the first one decoded comes before it
#[test]
fn a_track_without_a_packet_before_a_jump_takes_no_part_in_it() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record(&mut jumps, 0, (0, 40, 25)).unwrap();

    record(&mut jumps, 0, (5040, 40, 1)).unwrap();
    record(&mut jumps, 0, (5000, 40, 1)).unwrap();
    assert!(!jumps.every_track_past_the_open_jump());
    record(&mut jumps, 0, (5080, 40, 1)).unwrap();

    assert!(jumps.every_track_past_the_open_jump());
}

/// The picture's last frame ahead of the jump ends at 1,000 ms, and it goes
/// on at 6,000 ms. Its own step, 5,000 ms, closes the jump. The sound starts
/// after the jump, at 6,000 ms. One length closes a jump for the whole
/// file, so the sound is moved back by it too: it lands at 1,000 ms, beside
/// the picture's frame that the file has beside it
#[test]
fn a_track_that_starts_after_a_closed_jump_is_moved_back_by_it() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record(&mut jumps, 0, (0, 40, 25)).unwrap();
    let picture = record(&mut jumps, 0, (6000, 40, 2)).unwrap();
    jumps.close_open_jump();

    let sound = record(&mut jumps, 1, (6000, 32, 2)).unwrap();

    assert_eq!(lands(&jumps, 6000, picture[0]), ms(1000));
    assert_eq!(lands(&jumps, 6000, sound[0]), ms(1000));
    assert_eq!(lands(&jumps, 6032, sound[1]), ms(1032));
}

/// The picture's jump is open: the latest time ahead of it is 960 ms, and
/// its first packet lies at 6,000 ms. The sound starts at 6,010 ms, past
/// 3,480 ms halfway between them. It is moved back by the jump's length
/// once that is known, and takes no part in it. The picture's own step,
/// 5,000 ms, closes the jump. The sound's packets placed once the jump is
/// closed are moved back by it too
#[test]
fn a_track_that_starts_past_the_midpoint_of_an_open_jump_is_moved_back_by_it() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record(&mut jumps, 0, (0, 40, 25)).unwrap();

    let placed = record_each(&mut jumps, 2, &[(6000, 0), (6010, 1), (6040, 0), (6042, 1)]);
    assert!(jumps.every_track_past_the_open_jump());
    jumps.close_open_jump();
    let after_the_close = record(&mut jumps, 1, (6074, 32, 1)).unwrap();

    assert_eq!(lands(&jumps, 6000, placed[0][0].1), ms(1000));
    assert_eq!(each_lands(&jumps, &placed[1]), [ms(1010), ms(1042)]);
    assert_eq!(lands(&jumps, 6074, after_the_close[0]), ms(1074));
}

/// The picture's jump is open, halfway at 3,480 ms. The sound starts at 980
/// ms, ahead of that. Its first packet belongs ahead of the jump, and is
/// not moved by it. Its packet at 6,000 ms is its first after the jump.
/// Its own step, 6,000 less its end at 1,012 ms, is the shorter and closes
/// the jump. The picture pauses 12 ms at the join
#[test]
fn a_track_that_starts_before_the_midpoint_of_an_open_jump_belongs_ahead_of_it() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record(&mut jumps, 0, (0, 40, 25)).unwrap();

    let placed = record_each(
        &mut jumps,
        2,
        &[(6000, 0), (980, 1), (6000, 1), (6040, 0), (6032, 1)],
    );
    assert!(jumps.every_track_past_the_open_jump());
    jumps.close_open_jump();

    assert_eq!(lands(&jumps, 980, placed[1][0].1), ms(980));
    assert_eq!(lands(&jumps, 6000, placed[1][1].1), ms(1012));
    assert_eq!(lands(&jumps, 6000, placed[0][0].1), ms(1012));
}

/// The picture jumps twice: from its end at 1,000 ms to 6,000 ms, and from
/// its end at 7,000 ms to 20,000 ms. The lengths are 5,000 and 13,000 ms.
/// The sound starts at 20,000 ms, after both jumps, and is moved back by
/// both: it lands at 2,000 ms, as the picture's frame there does
#[test]
fn a_track_that_starts_after_two_closed_jumps_is_moved_back_by_both() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record(&mut jumps, 0, (0, 40, 25)).unwrap();
    record(&mut jumps, 0, (6000, 40, 25)).unwrap();
    jumps.close_open_jump();
    let picture = record(&mut jumps, 0, (20_000, 40, 2)).unwrap();
    jumps.close_open_jump();

    let sound = record(&mut jumps, 1, (20_000, 32, 1)).unwrap();

    assert_eq!(lands(&jumps, 20_000, picture[0]), ms(2000));
    assert_eq!(lands(&jumps, 20_000, sound[0]), ms(2000));
}

/// The AC-3's first packet after the jump comes once the length is known.
/// The picture runs on after the jump, as ffmpeg's stream gives it, and
/// its own step closed the jump: 9,000 less 1,000 ms. The AC-3's
/// first packet after the jump lies at 11,500 ms, and the length puts it
/// at 3,500 ms. Where the AC-3 ends at 1,024 ms, that is after its end. It
/// pauses there, and keeps the place the file's times give it. Where the
/// AC-3 ends at 3,552 ms instead, 3,500 ms lies before its end. It goes
/// straight on from its end, 52 ms later against the picture than the
/// file's times put it
#[test]
fn a_track_past_the_bound_pauses_or_goes_straight_on_from_its_own_end() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let late = |sound_ends_at: u64| {
        let mut jumps = program_stream(&entries);
        record(&mut jumps, 0, (0, 40, 25)).unwrap();
        record(&mut jumps, 1, (sound_ends_at % 32, 32, sound_ends_at / 32)).unwrap();
        let picture = record(&mut jumps, 0, (9000, 40, 63)).unwrap();
        assert!(ms(11_500) > ms(9000) + HELD_PAST_A_JUMP);
        jumps.close_open_jump();
        let sound = record(&mut jumps, 1, (11_500, 32, 2)).unwrap();
        assert_eq!(lands(&jumps, 9000, picture[0]), ms(1000));
        let sound = [
            lands(&jumps, 11_500, sound[0]),
            lands(&jumps, 11_532, sound[1]),
        ];

        (sound, jumps.take_warnings(&labels(), &[]))
    };

    let (sound, warnings) = late(1024);
    assert_eq!(sound, [ms(3500), ms(3532)]);
    assert!(
        warnings[1].contains("Track 1 pauses 2.476 s"),
        "{warnings:?}"
    );

    let (sound, warnings) = late(3552);
    assert_eq!(sound, [ms(3552), ms(3584)]);
    assert!(warnings[1].contains("lies 0.052 s later"), "{warnings:?}");
}

/// The picture after the jump starts with an open group of pictures. Its
/// first picture decoded lies at 6,080 ms, and two pictures shown ahead of
/// it follow at 6,000 and 6,040 ms. The picture's own step is taken from
/// 6,000 ms: 5,000 ms, shorter than the sound's 5,008 ms. So the picture
/// shown first after the jump follows the picture's end at 1,000 ms
#[test]
fn a_picture_shown_ahead_of_the_first_decoded_after_a_jump_gives_its_own_step() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record(&mut jumps, 0, (0, 40, 25)).unwrap();
    record(&mut jumps, 1, (0, 32, 31)).unwrap();

    let decoded_first = record(&mut jumps, 0, (6080, 40, 1)).unwrap();
    let shown_first = record(&mut jumps, 0, (6000, 40, 2)).unwrap();
    let sound = record(&mut jumps, 1, (6000, 32, 1)).unwrap();
    jumps.close_open_jump();

    assert_eq!(lands(&jumps, 6000, shown_first[0]), ms(1000));
    assert_eq!(lands(&jumps, 6080, decoded_first[0]), ms(1080));
    assert_eq!(lands(&jumps, 6000, sound[0]), ms(1000));
}

/// The ticks of 90 kHz of `millis` milliseconds
fn ticks(millis: u64) -> u64 {
    millis * 90
}

/// A part of AC-3 ends at 101,024 ms. The file's clock then steps back 30 s,
/// to 71,024 ms. The walk wrote it on ahead: the part after the step starts
/// 10 s after the latest time ahead of it, at 110,992 ms. It added 100,992
/// less 71,024 ms, and 10 s. The jump in ffmpeg's stream is closed as any
/// jump is: by 9,968 ms. The job is told of the step back the file has: the
/// ticks added less that length. A later jump of 7,952 ms that no step made
/// is told as a jump ahead
#[test]
fn a_jump_that_a_step_back_written_ahead_made_is_told_as_the_step_back() {
    let entries = [entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    let written_ahead = [StepBack {
        latest: ticks(100_992),
        resumes: ticks(110_992),
        added: ticks(39_968),
    }];
    record(&mut jumps, 0, (100_000, 32, 32)).unwrap();

    let after = record(&mut jumps, 0, (110_992, 32, 32)).unwrap();
    let later = record(&mut jumps, 0, (119_968, 32, 1)).unwrap();
    jumps.close_open_jump();

    assert_eq!(lands(&jumps, 110_992, after[0]), ms(101_024));
    assert_eq!(lands(&jumps, 119_968, later[0]), ms(102_048));
    let warnings = jumps.take_warnings(&labels(), &written_ahead);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("step back 30.000 s"), "{warnings:?}");
    assert!(warnings[1].contains("jump 7.952 s ahead"), "{warnings:?}");
}

/// Parts of AC-3 a second long start every 10 s: 19 jumps. The job is told
/// of the first 8 one by one, and of the other 11 in one more warning
#[test]
fn the_job_is_told_of_the_first_8_jumps_one_by_one_and_of_the_rest_by_their_count() {
    let entries = [entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    for part in 0..20 {
        record(&mut jumps, 0, (part * 10_000, 32, 32)).unwrap();
    }

    jumps.close_open_jump();

    let warnings = jumps.take_warnings(&labels(), &[]);
    assert_eq!(warnings.len(), 9, "{warnings:?}");
    for told in &warnings[..8] {
        assert!(told.contains("jump 8.976 s ahead"), "{warnings:?}");
    }

    assert!(warnings[8].contains("11 more times"), "{warnings:?}");
}

/// A step back of 30 s comes through ffmpeg's stream as a step ahead of a
/// clock's period, 2^33 ticks of 90 kHz, less 30 s. Each track's own step
/// is that, less its last frame. The job is told of a step back
#[test]
fn a_step_back_of_the_clock_closes_as_a_jump_and_is_told_as_a_step_back() {
    let entries = [entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record(&mut jumps, 0, (100_000, 32, 32)).unwrap();
    // 2^33 ticks of 90 kHz in milliseconds, to the nearest
    let period = 95_443_718;

    let after = record(&mut jumps, 0, (period + 71_024, 32, 1)).unwrap();
    jumps.close_open_jump();

    assert_eq!(lands(&jumps, period + 71_024, after[0]), ms(101_024));
    let warnings = jumps.take_warnings(&labels(), &[]);
    assert!(warnings[0].contains("step back 30.000 s"), "{warnings:?}");
    assert!(
        warnings[0].contains("Each track goes straight on"),
        "{warnings:?}"
    );
}

/// The step written ahead of the first test lies a period of the clock
/// later in ffmpeg's stream, where libavformat took the times past its
/// wrap. It is told as the step back it is
#[test]
fn a_step_written_ahead_a_period_later_in_ffmpegs_stream_is_told_as_the_step_back() {
    let entries = [entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    let written_ahead = [StepBack {
        latest: ticks(100_992),
        resumes: ticks(110_992),
        added: ticks(39_968),
    }];
    // 2^33 ticks of 90 kHz in milliseconds, to the nearest
    let period = 95_443_718;
    record(&mut jumps, 0, (period + 100_000, 32, 32)).unwrap();

    record(&mut jumps, 0, (period + 110_992, 32, 32)).unwrap();
    jumps.close_open_jump();

    let warnings = jumps.take_warnings(&labels(), &written_ahead);
    assert!(warnings[0].contains("step back 30.000 s"), "{warnings:?}");
}

/// Parts of AC-3 a second long start every 10 s: 9 jumps. The job is told
/// of the first 8 one by one, and of the ninth in one more warning
#[test]
fn a_ninth_jump_is_counted_as_one_more_time() {
    let entries = [entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    for part in 0..10 {
        record(&mut jumps, 0, (part * 10_000, 32, 32)).unwrap();
    }

    jumps.close_open_jump();

    let warnings = jumps.take_warnings(&labels(), &[]);
    assert_eq!(warnings.len(), 9, "{warnings:?}");
    assert!(warnings[8].contains(" 1 more time,"), "{warnings:?}");
}

/// 20 parts of picture and sound, each a second long, every 10 s: 19 jumps.
/// In the 13th part the sound starts 500 ms after the picture, once the
/// jump is closed, and pauses at that jump. The counting line counts the 11
/// jumps past the 8th, and not the pause
#[test]
fn the_counting_line_counts_the_jumps_and_not_the_pauses_at_them() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    for part in 0..20 {
        let start = part * 10_000;
        record(&mut jumps, 0, (start, 40, 25)).unwrap();
        let sound_from = match part {
            12 => {
                jumps.close_open_jump();
                start + 500
            }
            _ => start,
        };
        record(&mut jumps, 1, (sound_from, 32, 32)).unwrap();
    }

    jumps.close_open_jump();

    let warnings = jumps.take_warnings(&labels(), &[]);
    assert_eq!(warnings.len(), 9, "{warnings:?}");
    assert!(warnings[8].contains(" 11 more times,"), "{warnings:?}");
}

/// A part ends at 1,024 ms. The clock jumps ahead to a part at 20,000 ms,
/// which ends at 21,024 ms. The clock then steps back, written ahead to
/// 30,992 ms. The step lies within the second jump alone. The first is told
/// as the jump ahead it is: 20,000 less 1,024 ms
#[test]
fn a_step_written_ahead_is_told_at_the_jump_it_lies_within_and_not_at_an_earlier_one() {
    let entries = [entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    let written_ahead = [StepBack {
        latest: ticks(20_992),
        resumes: ticks(30_992),
        added: ticks(29_968),
    }];
    for start in [0, 20_000, 30_992] {
        record(&mut jumps, 0, (start, 32, 32)).unwrap();
    }

    jumps.close_open_jump();

    let warnings = jumps.take_warnings(&labels(), &written_ahead);
    assert!(warnings[0].contains("jump 18.976 s ahead"), "{warnings:?}");
    // 29,968 ms written ahead, less the length 30,992 less 21,024 ms
    assert!(warnings[1].contains("step back 20.000 s"), "{warnings:?}");
}

/// Each step written ahead is told at one jump: the one its span meets
/// most. The first step's span runs 120 ms into the second jump's. The
/// second jump is told by the second step alone: 9,988 ms written ahead,
/// less the length 21,000 less 11,512 ms
#[test]
fn each_step_written_ahead_is_told_at_the_one_jump_it_meets_most() {
    let entries = [entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    let written_ahead = [
        StepBack {
            latest: ticks(992),
            resumes: ticks(11_600),
            added: ticks(10_500),
        },
        StepBack {
            latest: ticks(11_480),
            resumes: ticks(21_000),
            added: ticks(9988),
        },
    ];
    record(&mut jumps, 0, (0, 32, 32)).unwrap();
    record(&mut jumps, 0, (11_000, 32, 16)).unwrap();
    record(&mut jumps, 0, (21_000, 32, 4)).unwrap();
    jumps.close_open_jump();

    let warnings = jumps.take_warnings(&labels(), &written_ahead);
    // 10,500 ms written ahead, less the length 11,000 less 1,024 ms
    assert!(warnings[0].contains("step back 0.524 s"), "{warnings:?}");
    assert!(warnings[1].contains("step back 0.500 s"), "{warnings:?}");
}

/// A gap of a second or less is kept as the file states it
#[test]
fn a_gap_of_a_second_or_less_is_no_jump() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record(&mut jumps, 0, (0, 40, 2)).unwrap();
    record(&mut jumps, 1, (0, 32, 2)).unwrap();

    let after = record(&mut jumps, 0, (1040, 40, 1)).unwrap();

    assert_eq!(after, [MovedBack::By(Duration::ZERO)]);
    assert_eq!(jumps.open_jump_at(), None);
    assert_eq!(jumps.take_warnings(&labels(), &[]), Vec::<String>::new());
}

/// A jump cannot be closed on a track whose frame length is not known
#[test]
fn a_jump_of_a_track_whose_frame_is_not_known_fails_by_name() {
    let unknown = [entry_of(1, None)];
    let mut jumps = program_stream(&unknown);
    record(&mut jumps, 0, (0, 40, 2)).unwrap();

    match record(&mut jumps, 0, (5000, 40, 1)) {
        Err(MuxError::Failed(reason)) => assert!(reason.contains("not known"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// A DVD's pictures state their times on I pictures alone. ffmpeg's read
/// times the last P picture ahead of the jump by the pictures after it, at
/// 6,000 ms, and that picture opens the jump. Its time is taken as the
/// picture's first after the jump. The B pictures shown ahead of it, at
/// 3,880 and 3,920 ms, come after it in the stream. They belong ahead of
/// the jump: they keep their times, and move the picture's end ahead of the
/// jump to 3,960 ms. The picture's own step is 2,040 ms, the sound's 6,000
/// less 4,096 ms. The sound's closes the jump, and the picture pauses 136
/// ms at the join
#[test]
fn a_picture_of_the_old_part_after_the_jumps_first_packet_keeps_its_time() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record_in_order(&mut jumps, &[(0, 0, 40, 97), (1, 0, 32, 128)]);

    let opener = jumps.place_packet(0, ms(6000), "x").unwrap();
    let old = record(&mut jumps, 0, (3880, 40, 2)).unwrap();
    let sound = record(&mut jumps, 1, (6000, 32, 3)).unwrap();
    let picture = record(&mut jumps, 0, (6040, 40, 3)).unwrap();
    assert!(jumps.every_track_past_the_open_jump());
    jumps.close_open_jump();

    assert_eq!(
        each_lands(&jumps, &[(3880, old[0]), (3920, old[1])]),
        [ms(3880), ms(3920)]
    );
    assert_eq!(lands(&jumps, 6000, sound[0]), ms(4096));
    assert_eq!(lands(&jumps, 6000, opener), ms(4096));
    assert_eq!(lands(&jumps, 6040, picture[0]), ms(4136));
    let warnings = jumps.take_warnings(&labels(), &[]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    for said in ["jump 1.904 s ahead", "Track 0 pauses 0.136 s"] {
        assert!(warnings[0].contains(said), "{said}: {warnings:?}");
    }
}

/// The picture has no packet between two jumps. The sound alone goes on
/// at 6,000 ms, and closes the first jump by 2,000 ms. The picture comes
/// first after the second jump, at 12,000 ms, more than a second past the
/// sound's latest at 9,968 ms. It opens the second jump. Its own step,
/// 12,000 less its end at 4,000 ms, less the first jump's 2,000 ms, is
/// 6,000 ms. The sound's own step, 12,000 less 10,000 ms, closes the second
/// jump. Both tracks go on at 8,000 ms, and the picture pauses 4 s there
#[test]
fn a_track_silent_between_two_jumps_that_comes_first_after_the_second_opens_it() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record_in_order(&mut jumps, &[(0, 0, 40, 100), (1, 0, 32, 125)]);
    let second = record(&mut jumps, 1, (6000, 32, 125)).unwrap();
    jumps.close_open_jump();

    let picture = record(&mut jumps, 0, (12_000, 40, 3)).unwrap();
    assert_eq!(jumps.open_jump_at(), Some(ms(12_000)));
    let sound = record(&mut jumps, 1, (12_000, 32, 3)).unwrap();
    jumps.close_open_jump();

    assert_eq!(lands(&jumps, 6000, second[0]), ms(4000));
    assert_eq!(lands(&jumps, 9968, second[124]), ms(7968));
    assert_eq!(lands(&jumps, 12_000, picture[0]), ms(8000));
    assert_eq!(lands(&jumps, 12_000, sound[0]), ms(8000));
    let warnings = jumps.take_warnings(&labels(), &[]);
    assert!(
        warnings[1].contains("Track 0 pauses 4.000 s"),
        "{warnings:?}"
    );
}

/// Two jumps. The first closes by the sound's own step: 6,000 less 1,024
/// ms. After the second, the picture's first picture decoded lies at
/// 20,080 ms, and a picture shown ahead of it at 20,000 ms. The picture's
/// own step is taken from 20,000 ms: 20,000 less its end at 7,000 ms. The
/// sound's, 20,000 less 7,024 ms, is shorter and closes the jump. The
/// picture's first picture shown after the jump lands 24 ms after its end
#[test]
fn an_earlier_first_time_after_a_second_jump_gives_the_own_step() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record_in_order(
        &mut jumps,
        &[
            (0, 0, 40, 25),
            (0, 6000, 40, 25),
            (1, 0, 32, 32),
            (1, 6000, 32, 32),
        ],
    );
    jumps.close_open_jump();

    let placed = record_each(
        &mut jumps,
        2,
        &[(20_080, 0), (20_000, 0), (20_000, 1), (20_040, 0)],
    );
    jumps.close_open_jump();

    assert_eq!(lands(&jumps, 20_000, placed[0][1].1), ms(2048));
    assert_eq!(lands(&jumps, 20_080, placed[0][0].1), ms(2128));
    assert_eq!(lands(&jumps, 20_000, placed[1][0].1), ms(2048));
}

/// The picture opens a jump at 6,000 ms. The latest time ahead of it is
/// the sound's at 992 ms, and halfway lies 3,496 ms. The sound's frames go
/// on without a gap past that, and its first frame after the jump, at
/// 3,520 ms, follows its end. Its own step of 0 ms closes the jump: each
/// track stays at its times, and the job is not told of a jump
#[test]
fn a_jump_of_no_length_is_not_told() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record_in_order(&mut jumps, &[(0, 0, 40, 25), (1, 0, 32, 32)]);

    let picture = jumps.place_packet(0, ms(6000), "x").unwrap();
    let sound = record(&mut jumps, 1, (1024, 32, 79)).unwrap();
    jumps.close_open_jump();

    assert_eq!(lands(&jumps, 6000, picture), ms(6000));
    assert_eq!(lands(&jumps, 3520, sound[78]), ms(3520));
    assert_eq!(jumps.take_warnings(&labels(), &[]), Vec::<String>::new());
}

/// The picture's frames end at 1,000 ms. The sound's first frame comes at
/// 6,000 ms, more than a second past the picture's latest, and opens a
/// jump in which it takes no part. The picture's first frame after the
/// jump, at 6,040 ms, gives the length: 5,040 ms. The sound lands at 960
/// ms, 40 ms ahead of the picture, as the file has it
#[test]
fn a_tracks_first_packet_that_lies_past_every_track_opens_a_jump() {
    let entries = [entry_of(1, Some(ms(40))), entry_of(2, Some(ms(32)))];
    let mut jumps = program_stream(&entries);
    record(&mut jumps, 0, (0, 40, 25)).unwrap();

    let placed = record_each(&mut jumps, 2, &[(6000, 1), (6040, 0), (6032, 1), (6080, 0)]);
    assert!(jumps.every_track_past_the_open_jump());
    jumps.close_open_jump();

    assert_eq!(lands(&jumps, 6000, placed[1][0].1), ms(960));
    assert_eq!(lands(&jumps, 6040, placed[0][0].1), ms(1000));
}
