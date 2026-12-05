use super::Mp4Error;
use super::boxes::{BoxPath, Fields, u32_at};

/// A rate of 1 in an edit's 16.16 fixed-point media rate
const NORMAL_RATE: i32 = 0x1_0000;

/// A track's edit list, in one of the shapes the clock takes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditList {
    /// No `elst`, or one without entries
    Absent,
    /// One media edit at rate 1. Media edits that play the media on, each
    /// from where the one before it ends, are one (`played_on`)
    Media(MediaEdit),
    /// An empty edit, then one media edit at rate 1
    Delayed {
        /// The empty edit's duration, in the `mvhd` timescale
        empty: u64,
        media: MediaEdit,
    },
    Unsupported(EditRefusal),
}

/// An edit that plays the media from `media_time`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MediaEdit {
    /// In the `mvhd` timescale. 0 plays the media to its end
    pub(crate) segment_duration: u64,
    /// In the `mdhd` timescale
    pub(crate) media_time: u64,
}

/// Why the clock does not take a track's edit list. A message has no
/// subject: "plays 2 parts of the media"
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EditRefusal {
    #[error("plays {0} parts of the media")]
    SeveralMediaEdits(usize),
    #[error("holds a frame still")]
    Dwell,
    /// The rate in 16.16 fixed point
    #[error("plays at {} times the media's speed", f64::from(*.0) / 65536.0)]
    Rate(i32),
    #[error("has no media edit")]
    NoMediaEdit,
    #[error("has an empty edit after its first entry")]
    LateEmptyEdit,
    /// A media time below -1, which marks an empty edit
    #[error("starts the media at {0}")]
    NegativeMediaTime(i64),
}

/// One entry of an `elst`
#[derive(Debug, Clone, Copy)]
struct Edit {
    /// In the `mvhd` timescale
    segment_duration: u64,
    /// In the `mdhd` timescale. -1 marks an empty edit
    media_time: i64,
    /// In 16.16 fixed point
    media_rate: i32,
}

/// The timescales an edit list is read in
#[derive(Debug, Clone, Copy)]
pub(super) struct Timescales {
    /// From `mvhd`. Never 0
    pub(super) movie: u32,
    /// From `mdhd`. Never 0
    pub(super) media: u32,
}

/// The edit list in the body of an `elst`
pub(super) fn parse_elst(
    body: &[u8],
    path: &BoxPath,
    timescales: Timescales,
) -> Result<EditList, Mp4Error> {
    let mut fields = Fields::new(body, path);
    let (version, _) = fields.version_and_flags()?;
    let count = fields.u32()?;
    let width = if version == 1 { 20 } else { 12 };
    let entries = fields.entries(count, width)?;
    let edits: Vec<Edit> = (entries.chunks_exact(width))
        .map(|entry| {
            let word = |at| u32_at(entry, at);
            let (segment_duration, media_time) = match version {
                1 => (
                    u64::from(word(0)) << 32 | u64::from(word(4)),
                    (u64::from(word(8)) << 32 | u64::from(word(12))) as i64,
                ),
                _ => (u64::from(word(0)), i64::from(word(4) as i32)),
            };
            Edit {
                segment_duration,
                media_time,
                media_rate: word(width - 4) as i32,
            }
        })
        .collect();

    Ok(edit_list_from(&edits, timescales))
}

/// The shape of `edits`. mkvmerge skips the entries it cannot apply, and
/// times the rest (`r_qtmp4.cpp:2685-2788`). The clock refuses them instead
fn edit_list_from(edits: &[Edit], timescales: Timescales) -> EditList {
    let (empty, media) = match edits {
        [] => return EditList::Absent,
        [first, rest @ ..] if first.media_time == -1 => (Some(first), rest),
        all => (None, all),
    };

    for edit in empty.into_iter().chain(media) {
        let refusal = match edit.media_rate {
            NORMAL_RATE => continue,
            0 => EditRefusal::Dwell,
            rate => EditRefusal::Rate(rate),
        };
        return EditList::Unsupported(refusal);
    }

    if let Some(edit) = media.iter().find(|edit| edit.media_time < 0) {
        return EditList::Unsupported(match edit.media_time {
            -1 => EditRefusal::LateEmptyEdit,
            time => EditRefusal::NegativeMediaTime(time),
        });
    }

    let media = match media {
        [] => return EditList::Unsupported(EditRefusal::NoMediaEdit),
        [edit] => MediaEdit {
            segment_duration: edit.segment_duration,
            media_time: edit.media_time as u64,
        },
        several => match played_on(several, timescales) {
            Some(media) => media,
            None => return EditList::Unsupported(EditRefusal::SeveralMediaEdits(several.len())),
        },
    };

    match empty {
        Some(empty) => EditList::Delayed {
            empty: empty.segment_duration,
            media,
        },
        None => EditList::Media(media),
    }
}

/// `edits`, media edits at rate 1, as one media edit, where each edit
/// starts the media where the one before it ends. An edit ends at its media
/// time and its segment duration. The segment duration is in the movie's
/// timescale, so it is rounded to one of its ticks. A start less than one
/// such tick from that end follows on. `None` where an edit leaves a gap
/// or plays media twice, and where an edit ahead of the last plays the
/// media to its end
fn played_on(edits: &[Edit], timescales: Timescales) -> Option<MediaEdit> {
    let movie = i128::from(timescales.movie);
    let media = i128::from(timescales.media);
    // both ends in ticks of the media times the movie's timescale, where a
    // tick of the movie's timescale is `media`
    let follows = |pair: &[Edit]| {
        let [edit, next] = pair else {
            return false;
        };
        let ends = i128::from(edit.media_time) * movie + i128::from(edit.segment_duration) * media;
        let starts = i128::from(next.media_time) * movie;
        edit.segment_duration != 0 && (starts - ends).abs() < media
    };
    let last = edits.last()?;
    let segment_duration = match last.segment_duration {
        0 => 0,
        _ => (edits.iter()).fold(0u64, |sum, edit| sum.saturating_add(edit.segment_duration)),
    };

    (edits.windows(2).all(follows)).then_some(MediaEdit {
        segment_duration,
        media_time: edits[0].media_time as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(segment_duration: u64, media_time: i64) -> Edit {
        Edit {
            segment_duration,
            media_time,
            media_rate: NORMAL_RATE,
        }
    }

    /// A movie of milliseconds and media of 24 ticks a second
    const MILLIS_AND_24: Timescales = Timescales {
        movie: 1000,
        media: 24,
    };

    fn edit_list_from(edits: &[Edit]) -> EditList {
        super::edit_list_from(edits, MILLIS_AND_24)
    }

    #[test]
    fn one_media_edit_or_an_empty_edit_and_one_media_edit_are_the_shapes_taken() {
        let media = MediaEdit {
            segment_duration: 600,
            media_time: 2002,
        };
        assert_eq!(edit_list_from(&[]), EditList::Absent);
        assert_eq!(edit_list_from(&[edit(600, 2002)]), EditList::Media(media));
        assert_eq!(
            edit_list_from(&[edit(50, -1), edit(600, 2002)]),
            EditList::Delayed { empty: 50, media },
        );
    }

    #[test]
    fn every_other_shape_is_refused_with_its_reason() {
        let refused = |edits: &[Edit]| match edit_list_from(edits) {
            EditList::Unsupported(refusal) => refusal,
            shape => panic!("{shape:?} taken"),
        };
        let at_rate = |media_rate| Edit {
            media_rate,
            ..edit(600, 0)
        };

        assert_eq!(
            refused(&[edit(300, 0), edit(300, 900)]),
            EditRefusal::SeveralMediaEdits(2),
        );
        assert_eq!(
            refused(&[edit(10, -1), edit(300, 0), edit(300, 900)]),
            EditRefusal::SeveralMediaEdits(2),
        );
        assert_eq!(refused(&[at_rate(0)]), EditRefusal::Dwell);
        assert_eq!(refused(&[at_rate(0x2_0000)]), EditRefusal::Rate(0x2_0000));
        assert_eq!(refused(&[edit(10, -1)]), EditRefusal::NoMediaEdit);
        assert_eq!(
            refused(&[edit(600, 0), edit(10, -1)]),
            EditRefusal::LateEmptyEdit,
        );
        assert_eq!(
            refused(&[edit(600, -5)]),
            EditRefusal::NegativeMediaTime(-5),
        );
        // mkvmerge skips an empty edit at another rate, and so does not
        // delay the track
        let slow_empty = Edit {
            media_rate: 0x8000,
            ..edit(10, -1)
        };
        assert_eq!(
            refused(&[slow_empty, edit(600, 0)]),
            EditRefusal::Rate(0x8000),
        );
    }

    /// Media edits that play the media on, each from where the one before
    /// it ends, are one media edit from the first one's media time. Its
    /// segment is all of theirs. 500 ms at 24 ticks a second is 12 ticks
    #[test]
    fn media_edits_that_play_the_media_on_are_one_media_edit() {
        let joined = |segment_duration, media_time| {
            EditList::Media(MediaEdit {
                segment_duration,
                media_time,
            })
        };

        assert_eq!(
            edit_list_from(&[edit(500, 2), edit(500, 14), edit(1000, 26)]),
            joined(2000, 2),
        );
        assert_eq!(
            edit_list_from(&[edit(10, -1), edit(500, 2), edit(500, 14)]),
            EditList::Delayed {
                empty: 10,
                media: MediaEdit {
                    segment_duration: 1000,
                    media_time: 2,
                },
            },
        );
        // a last edit that plays the media to its end makes one that does
        assert_eq!(edit_list_from(&[edit(500, 2), edit(0, 14)]), joined(0, 2));
    }

    /// The segment of an edit is rounded to a tick of the movie's
    /// timescale. 10 frames of 1001 ticks of 24000 a second last 250.25
    /// ticks of 600 a second
    #[test]
    fn a_start_less_than_one_tick_of_the_movie_from_the_edit_before_follows_on() {
        let timescales = Timescales {
            movie: 600,
            media: 24_000,
        };
        let shape = |edits: &[Edit]| super::edit_list_from(edits, timescales);
        let media_edit = |segment_duration| {
            EditList::Media(MediaEdit {
                segment_duration,
                media_time: 0,
            })
        };

        assert_eq!(shape(&[edit(250, 0), edit(250, 10_010)]), media_edit(500));
        assert_eq!(shape(&[edit(251, 0), edit(250, 10_010)]), media_edit(501));
        // one tick of the movie, 40 of the media, is not a rounding
        assert_eq!(
            shape(&[edit(250, 0), edit(250, 10_040)]),
            EditList::Unsupported(EditRefusal::SeveralMediaEdits(2)),
        );
        assert_eq!(
            shape(&[edit(250, 0), edit(250, 9_960)]),
            EditList::Unsupported(EditRefusal::SeveralMediaEdits(2)),
        );
    }

    /// An edit that leaves out media, plays media twice, or plays the
    /// media to its end ahead of another edit keeps the list refused
    #[test]
    fn media_edits_with_a_gap_or_an_overlap_stay_refused() {
        let refused = EditList::Unsupported(EditRefusal::SeveralMediaEdits(2));

        // a gap of one tick of the media
        assert_eq!(edit_list_from(&[edit(500, 2), edit(500, 15)]), refused);
        // an overlap of one tick
        assert_eq!(edit_list_from(&[edit(500, 2), edit(500, 13)]), refused);
        // the same media again
        assert_eq!(edit_list_from(&[edit(500, 2), edit(500, 2)]), refused);
        assert_eq!(edit_list_from(&[edit(0, 2), edit(500, 2)]), refused);
        assert_eq!(
            edit_list_from(&[edit(500, 2), edit(500, 14), edit(500, 27)]),
            EditList::Unsupported(EditRefusal::SeveralMediaEdits(3)),
        );
    }
}
