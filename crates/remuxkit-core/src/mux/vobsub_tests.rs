//! How long a VobSub picture is shown, read from its sub-picture unit as
//! DVD-Video lays one out: its length, the place of its first control
//! sequence, and sequences that each start with a delay in steps of 1024
//! ticks of 90 kHz and the place of the next

use std::time::Duration;

use super::vobsub::vobsub_display_time;
use crate::testing::{VobSubCue, sub_picture_unit};

fn unit(shown_steps: u16) -> Vec<u8> {
    let cue = VobSubCue {
        stream: 0,
        millis: 0,
        shown_steps,
        width: 4,
    };

    sub_picture_unit(&cue)
}

/// 88 steps of 1024 ticks of 90 kHz are 90,112 ticks: 1.001244444 s, to
/// the nanosecond below. mkvmerge writes such a block 1001 ms long
/// [measured]
#[test]
fn a_picture_is_shown_until_the_sequence_that_stops_the_display() {
    assert_eq!(
        vobsub_display_time(&unit(88)),
        Some(Duration::from_nanos(1_001_244_444))
    );
    // 360 steps are 4.096 s exactly
    assert_eq!(
        vobsub_display_time(&unit(360)),
        Some(Duration::from_millis(4096))
    );
    assert_eq!(vobsub_display_time(&unit(0)), Some(Duration::ZERO));
}

/// A unit of one control sequence, at 4, that shows the picture and names
/// its own place as the next: no command stops the display
#[test]
fn a_picture_that_is_never_stopped_has_no_display_time() {
    let shown = [0x00, 0x0A, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x01, 0xFF];

    assert_eq!(vobsub_display_time(&shown), None);
}

/// CHG_COLCON's parameters start with their own length, those two bytes
/// counted. Here they are 4 bytes, the last two 0xFF, which would end the
/// commands if they were read as one. The display stops after them, 45
/// steps into the unit's one sequence
#[test]
fn the_command_that_changes_colours_is_passed_over_by_its_length() {
    let spu = [
        0x00, 0x0F, 0x00, 0x04, 0x00, 0x2D, 0x00, 0x04, 0x07, 0x00, 0x04, 0xFF, 0xFF, 0x02, 0xFF,
    ];

    assert_eq!(
        vobsub_display_time(&spu),
        Some(Duration::from_nanos(45 * 1024 * 1_000_000_000 / 90_000))
    );
}

#[test]
fn a_unit_that_cannot_be_read_has_no_display_time() {
    assert_eq!(vobsub_display_time(&[]), None);
    assert_eq!(vobsub_display_time(&[0x00, 0x10, 0x00]), None);
    // the first sequence lies past the unit's end
    let past_its_end = [0x00, 0x08, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00];
    assert_eq!(vobsub_display_time(&past_its_end), None);
    // a command DVD-Video does not name ends the read, before STP_DSP
    let unnamed = [0x00, 0x0A, 0x00, 0x04, 0x00, 0x10, 0x00, 0x04, 0x09, 0x02];
    assert_eq!(vobsub_display_time(&unnamed), None);
}
