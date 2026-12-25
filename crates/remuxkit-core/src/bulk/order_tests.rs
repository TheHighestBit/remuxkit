use super::test_season::{Episode, commentary, episode, files, hevc, pgs, sound, with};
use super::{OrderEvidence, SizeLine, SizeOrder, order_evidence, rows};
use crate::probe::Track;
use crate::spec::AudioCodec;

const MIB: u64 = 1 << 20;

/// An English PGS track of `mib` MiB. 0 is one whose size is not known
fn sized(mib: u64) -> Track {
    with(pgs("en", ""), |common| {
        common.size_bytes = (mib != 0).then_some(mib * MIB);
    })
}

/// An episode with a subtitle of each of `sizes`
fn subtitles(sizes: &[u64]) -> Episode {
    let mut tracks = vec![hevc()];
    tracks.extend(sizes.iter().map(|mib| sized(*mib)));

    episode(tracks)
}

/// The evidence of the row at `row`
fn evidence(season: &[Episode], row: usize) -> Option<OrderEvidence> {
    let files = files(season);

    order_evidence(row, &rows(&files), &files)
}

/// A line with its sizes in MiB
fn line(files: &[usize], sizes: &[(u64, u64)], order: SizeOrder) -> SizeLine {
    SizeLine {
        files: files.to_vec(),
        sizes: (sizes.iter())
            .map(|(min, max)| (*max != 0).then_some((min * MIB, max * MIB)))
            .collect(),
        order,
    }
}

/// The strip of the doc: nine episodes agree, and one has its two the other
/// way round
#[test]
fn a_file_with_its_sizes_the_other_way_round_is_named_and_can_be_skipped() {
    let mut season: Vec<Episode> = (0..9)
        .map(|n| subtitles(&[14 + n % 6, 21 + n % 7]))
        .collect();
    season.insert(6, subtitles(&[24, 16]));

    let expected = OrderEvidence {
        rows: vec![1, 2],
        lines: vec![
            line(
                &[0, 1, 2, 3, 4, 5, 7, 8, 9],
                &[(14, 19), (21, 27)],
                SizeOrder::Usual,
            ),
            line(&[6], &[(24, 24), (16, 16)], SizeOrder::OtherWay),
        ],
        skip: vec![6],
        name: None,
    };
    assert_eq!(evidence(&season, 1), Some(expected.clone()));
    // an answer on either row is one for both
    assert_eq!(evidence(&season, 2), Some(expected));
    assert_eq!(evidence(&season, 0), None, "the video needs no order");
}

#[test]
fn a_file_with_forced_subtitles_in_the_place_of_full_ones_is_named() {
    let mut season: Vec<Episode> = (0..5).map(|n| subtitles(&[20 + n, 28 + n])).collect();
    // twice as long as the others, with the same subtitles
    season.push(subtitles(&[40, 57]));
    season.push(subtitles(&[1, 21]));

    let evidence = evidence(&season, 1).expect("rows by order");
    let usual = line(&[0, 1, 2, 3, 4, 5], &[(20, 40), (28, 57)], SizeOrder::Usual);
    let unlike = line(&[6], &[(1, 1), (21, 21)], SizeOrder::Unlike);
    assert_eq!(evidence.lines, [usual, unlike]);
    assert_eq!(evidence.skip, [6]);
}

#[test]
fn forced_subtitles_of_more_lines_than_usual_are_not_unlike_the_others() {
    let mut season: Vec<Episode> = (0..7).map(|n| subtitles(&[1 + n % 3, 40])).collect();
    season.push(subtitles(&[9, 41]));
    let forced = evidence(&season, 1).expect("rows by order");
    assert_eq!(forced.lines.len(), 1);
    assert_eq!(forced.lines[0].order, SizeOrder::Usual);
    assert!(forced.skip.is_empty());

    // full ones in their place are
    season.push(subtitles(&[30, 41]));
    assert_eq!(evidence(&season, 1).expect("rows by order").skip, [8]);
}

#[test]
fn no_file_is_skipped_unless_twice_as_many_agree() {
    let (one_way, other) = (|| subtitles(&[14, 21]), || subtitles(&[24, 16]));
    let skipped = |season: &[Episode]| evidence(season, 1).expect("rows by order").skip;

    assert_eq!(skipped(&[one_way(), one_way()]), [0; 0]);
    assert_eq!(skipped(&[one_way(), other()]), [0; 0]);
    assert_eq!(skipped(&[one_way(), one_way(), other()]), [2]);
    let three_to_two = [one_way(), other(), one_way(), other(), one_way()];
    assert_eq!(skipped(&three_to_two), [0; 0]);
    let four_to_two = [one_way(), other(), one_way(), other(), one_way(), one_way()];
    assert_eq!(skipped(&four_to_two), [1, 3]);
}

/// The usual way is that of most files, also when the first one is odd
#[test]
fn the_first_file_can_be_the_odd_one() {
    let season = [
        subtitles(&[24, 16]),
        subtitles(&[14, 21]),
        subtitles(&[15, 22]),
    ];

    let found = evidence(&season, 1).expect("rows by order");

    assert_eq!(
        found.lines,
        [
            line(&[1, 2], &[(14, 15), (21, 22)], SizeOrder::Usual),
            line(&[0], &[(24, 24), (16, 16)], SizeOrder::OtherWay),
        ]
    );
    assert_eq!(found.skip, [0]);
}

/// Two sounds at one constant bitrate come to the same size
#[test]
fn sizes_within_five_percent_and_unknown_ones_say_nothing() {
    let season = [
        subtitles(&[100, 200]),
        subtitles(&[100, 200]),
        subtitles(&[100, 95]),
        subtitles(&[100, 94]),
        subtitles(&[100, 0]),
    ];

    let found = evidence(&season, 1).expect("rows by order");

    assert_eq!(
        found.lines,
        [
            line(&[0, 1], &[(100, 100), (200, 200)], SizeOrder::Usual),
            line(&[3], &[(100, 100), (94, 94)], SizeOrder::OtherWay),
            line(&[2], &[(100, 100), (95, 95)], SizeOrder::Alike),
            line(&[4], &[(100, 100), (0, 0)], SizeOrder::Unknown),
        ]
    );
    assert_eq!(found.skip, [3]);
    let said: Vec<String> = found
        .lines
        .iter()
        .map(|line| line.order.to_string())
        .collect();
    assert_eq!(
        said,
        [
            "",
            "the other way round",
            "the sizes are alike and do not help",
            "the sizes are not known",
        ]
    );
}

#[test]
fn sizes_that_are_alike_in_every_file_leave_one_line() {
    let season = [
        subtitles(&[50, 50]),
        subtitles(&[60, 60]),
        subtitles(&[60, 61]),
    ];

    let found = evidence(&season, 1).expect("rows by order");

    let alike = line(&[0, 1, 2], &[(50, 60), (50, 61)], SizeOrder::Alike);
    assert_eq!(found.lines, [alike]);
    assert_eq!(found.skip, [0; 0]);
}

/// Of three tracks, nothing says which of them a file has swapped
#[test]
fn three_tracks_show_their_sizes_and_offer_no_skip() {
    let season = [
        subtitles(&[10, 20, 30]),
        subtitles(&[11, 21, 31]),
        subtitles(&[10, 30, 20]),
    ];

    let found = evidence(&season, 3).expect("rows by order");

    assert_eq!(found.rows, [1, 2, 3]);
    assert_eq!(
        found.lines,
        [
            line(&[0, 1], &[(10, 11), (20, 21), (30, 31)], SizeOrder::Usual),
            line(&[2], &[(10, 10), (30, 30), (20, 20)], SizeOrder::OtherWay),
        ]
    );
    assert_eq!(found.skip, [0; 0]);
}

/// The unclear file has its own question
#[test]
fn a_file_with_another_number_of_them_is_not_in_the_evidence() {
    let season = [
        subtitles(&[14, 21]),
        subtitles(&[15, 22]),
        subtitles(&[14, 15, 16]),
    ];

    let found = evidence(&season, 1).expect("rows by order");

    let usual = line(&[0, 1], &[(14, 15), (21, 22)], SizeOrder::Usual);
    assert_eq!(found.lines, [usual]);
}

/// A copy of the second of two commentaries is only as sure as the order of
/// the two
#[test]
fn a_copy_goes_by_the_order_of_the_tracks_the_copies_are_made_from() {
    let pair = |first: u64, second: u64| {
        let sized = |mib| {
            with(commentary(sound("dts", 2, "en", "")), |common| {
                common.size_bytes = Some(mib * MIB);
            })
        };
        episode(vec![sized(first), sized(second)]).with_copy(1, AudioCodec::Aac)
    };
    let season = [pair(100, 200), pair(110, 210), pair(200, 100)];

    // the first, the second and the copy
    let found = evidence(&season, 2).expect("rows by order");

    assert_eq!(found.rows, [0, 1]);
    assert_eq!(found.skip, [2]);
}
