//! The hold of a bare stream's frames from one keyframe to the next: each
//! access unit a block of its units behind lengths of four bytes (ISO/IEC
//! 14496-15, 4.3.2), given in the order the frames are read, each with its
//! place among the frames in the order of their counts

use super::frame_run::{FrameRun, GivenFrame, Picture};

/// A picture of `order`, kept, that no other refers to
fn picture(order: i64, keyframe: bool) -> Picture {
    Picture {
        order,
        keyframe,
        discardable: false,
        left_out: false,
        ahead: Vec::new(),
    }
}

/// Reads `unit` into `run`. `starts` says whether it starts an access unit,
/// and `picture` gives the picture it starts
fn read(run: &mut FrameRun, unit: &[u8], starts: bool, picture: Option<Picture>) {
    let (start, bytes) = run.begin_unit();
    bytes.extend_from_slice(unit);
    run.end_unit(start).unwrap();
    if starts {
        run.start_access_unit(start);
    }
    if let Some(picture) = picture {
        run.picture(picture, |_| false);
    }
}

/// Reads a picture of one unit, `[tag]`, which starts its access unit
fn read_picture(run: &mut FrameRun, tag: u8, picture: Picture) {
    read(run, &[tag], true, Some(picture));
}

/// Each frame the run gives, as its bytes, its place and its keyframe flag
fn given(run: &mut FrameRun) -> Vec<(Vec<u8>, u64, bool)> {
    let mut out = Vec::new();
    while let Some(GivenFrame {
        bytes,
        shown,
        keyframe,
        ..
    }) = run.take_frame()
    {
        out.push((bytes.to_vec(), shown, keyframe));
    }

    out
}

/// A frame of one unit of one byte, `tag`, behind its length
fn block(tag: u8) -> Vec<u8> {
    vec![0, 0, 0, 1, tag]
}

/// A keyframe's frame and three frames that refer to it, and a keyframe
/// shown after them. The three are shown in the order of their counts:
/// I P B B as I B B P
#[test]
fn a_run_is_given_once_its_next_keyframe_is_read_each_frame_at_its_place_by_count() {
    let mut run = FrameRun::default();
    read_picture(&mut run, 1, picture(0, true));
    read_picture(&mut run, 2, picture(3, false));
    read_picture(&mut run, 3, picture(1, false));
    read_picture(&mut run, 4, picture(2, false));
    assert!(!run.has_a_run(), "the run lasts until its next keyframe");

    read_picture(&mut run, 5, picture(4, true));

    assert_eq!(
        given(&mut run),
        [
            (block(1), 0, true),
            (block(2), 3, false),
            (block(3), 1, false),
            (block(4), 2, false),
        ]
    );
    // the last run ends with the stream, after the four shown ahead of it
    read_picture(&mut run, 6, picture(5, false));
    assert!(!run.end_the_stream());
    assert_eq!(given(&mut run), [(block(5), 4, true), (block(6), 5, false)]);
}

/// A leading picture of a keyframe is read after it and shown before it.
/// Its count is below the keyframe's, and below 0 where the keyframe's is
/// 0. Of two frames of one count, the one read first is shown first
#[test]
fn a_count_below_0_is_shown_ahead_and_a_tie_goes_by_the_order_read() {
    let mut run = FrameRun::default();
    read_picture(&mut run, 1, picture(0, true));
    read_picture(&mut run, 2, picture(-2, false));
    read_picture(&mut run, 3, picture(-1, false));
    read_picture(&mut run, 4, picture(3, false));
    read_picture(&mut run, 5, picture(3, false));
    read_picture(&mut run, 6, picture(9, true));

    let places: Vec<u64> = given(&mut run).iter().map(|frame| frame.1).collect();
    assert_eq!(places, [2, 0, 1, 3, 4]);
}

/// An access unit is a block of its units, each behind its length in four
/// bytes. Units that go ahead of a picture go in front of its access unit
#[test]
fn an_access_units_units_lie_behind_lengths_and_units_ahead_go_in_front() {
    let mut run = FrameRun::default();
    // a delimiter, then the keyframe's slice, which joins its unit, then a
    // unit of the same access unit
    read(&mut run, &[0x46, 0x01], true, None);
    let ahead = [&[0, 0, 0, 2, 0x40, 0x01][..], &[0, 0, 0, 1, 0x42]].concat();
    let keyframe = Picture {
        ahead,
        ..picture(0, true)
    };
    read(&mut run, &[0x26, 0x01, 0xAF], false, Some(keyframe));
    read(&mut run, &[0x7C, 0x01, 0x99], false, None);
    read_picture(&mut run, 0x02, picture(1, true));

    let frames = given(&mut run);
    let expected = [
        &[0, 0, 0, 2, 0x40, 0x01][..],
        &[0, 0, 0, 1, 0x42],
        &[0, 0, 0, 2, 0x46, 0x01],
        &[0, 0, 0, 3, 0x26, 0x01, 0xAF],
        &[0, 0, 0, 3, 0x7C, 0x01, 0x99],
    ]
    .concat();
    assert_eq!(frames, [(expected, 0, true)]);
}

/// Where a picture puts units ahead of its access unit, the units of the
/// access unit read ahead of the picture that the rules name give way to
/// them. The others stay, behind the units put ahead
#[test]
fn units_named_by_the_rules_give_way_to_the_units_a_picture_puts_ahead() {
    let mut run = FrameRun::default();
    read_picture(&mut run, 1, picture(0, true));
    // two units of kind 7, a unit of kind 6 between them, and the
    // picture's first unit
    read(&mut run, &[7, 0xA1], true, None);
    read(&mut run, &[6, 0xA2, 0xA3], false, None);
    read(&mut run, &[7, 0xA4], false, None);
    let ahead = [&[0, 0, 0, 2, 7, 0xB1][..], &[0, 0, 0, 1, 8]].concat();
    let keyframe = Picture {
        ahead,
        ..picture(1, true)
    };
    let (start, bytes) = run.begin_unit();
    bytes.extend_from_slice(&[5, 0xC1]);
    run.end_unit(start).unwrap();
    run.picture(keyframe, |unit| unit[0] == 7);
    assert_eq!(given(&mut run), [(block(1), 0, true)]);
    read_picture(&mut run, 2, picture(2, true));

    let expected = [
        &[0, 0, 0, 2, 7, 0xB1][..],
        &[0, 0, 0, 1, 8],
        &[0, 0, 0, 3, 6, 0xA2, 0xA3],
        &[0, 0, 0, 2, 5, 0xC1],
    ]
    .concat();
    assert_eq!(given(&mut run), [(expected, 1, true)]);
}

/// A picture left out is not given, and its access unit's bytes go. It
/// keeps its place among the frames of its run in the order of their
/// counts. The pictures ahead of the first keyframe that is kept are a run
/// of their own. The run counts the pictures left out
#[test]
fn a_picture_left_out_keeps_its_place_and_its_bytes_go() {
    let mut run = FrameRun::default();
    let left_out = |order| Picture {
        left_out: true,
        ..picture(order, false)
    };
    read_picture(&mut run, 1, left_out(5));
    read_picture(&mut run, 2, left_out(6));
    read_picture(&mut run, 3, picture(8, true));
    read_picture(&mut run, 4, left_out(7));
    // a keyframe left out ends no run
    let left_out_keyframe = Picture {
        keyframe: true,
        ..left_out(7)
    };
    read_picture(&mut run, 7, left_out_keyframe);
    read_picture(&mut run, 5, picture(9, false));
    assert_eq!(
        run.held_bytes(),
        2 * block(3).len(),
        "no bytes of those left out"
    );
    read_picture(&mut run, 6, picture(10, true));

    // two places ahead of the keyframe's run, then 7, 7, 8, 9 by count
    assert_eq!(given(&mut run), [(block(3), 4, true), (block(5), 5, false)]);
    assert_eq!(run.left_out(), 4);
    assert!(!run.end_the_stream());
    assert_eq!(given(&mut run), [(block(6), 6, true)]);
}

/// The units read after the stream's last picture, of an access unit that
/// has no picture, are left out
#[test]
fn units_of_an_access_unit_without_a_picture_at_the_end_are_left_out() {
    let mut run = FrameRun::default();
    read_picture(&mut run, 1, picture(0, true));
    read(&mut run, &[0x46, 0x01], true, None);
    read(&mut run, &[0x4E, 0x01, 0x05], false, None);

    assert!(run.end_the_stream());
    assert_eq!(given(&mut run), [(block(1), 0, true)]);
}
