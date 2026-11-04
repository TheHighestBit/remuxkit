use super::Mp4Error;
use super::boxes::{BoxPath, Fields, u32_at};

/// A rate of 1 in an edit's 16.16 fixed-point media rate
const NORMAL_RATE: i32 = 0x1_0000;

// TODO: step 2 applies the edit to the track's times
/// A track's edit list, in one of the shapes the clock takes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditList {
    /// No `elst`, or one without entries
    Absent,
    /// One media edit at rate 1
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
pub(crate) enum EditRefusal {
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

/// The edit list in the body of an `elst`
pub(super) fn parse_elst(body: &[u8], path: &BoxPath) -> Result<EditList, Mp4Error> {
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

    Ok(edit_list_from(&edits))
}

/// The shape of `edits`. mkvmerge skips the entries it cannot apply, and
/// times the rest (`r_qtmp4.cpp:2685-2788`). The clock refuses them instead
fn edit_list_from(edits: &[Edit]) -> EditList {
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
        several => return EditList::Unsupported(EditRefusal::SeveralMediaEdits(several.len())),
    };

    match empty {
        Some(empty) => EditList::Delayed {
            empty: empty.segment_duration,
            media,
        },
        None => EditList::Media(media),
    }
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
}
