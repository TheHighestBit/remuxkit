use crate::probe::TrackCommon;

/// How everything outside the spec names a track
#[derive(
    Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct TrackRef {
    /// 0 = the input, n = `extras[n-1]`
    pub source: usize,
    pub id: u64,
    /// 0 = the track itself, n = the nth track derived from it
    #[serde(default, skip_serializing_if = "is_zero")]
    pub derived: u16,
}

/// Whether a `derived` number is left out of the JSON. A spec written
/// before derived tracks existed then reads and writes as it did
pub(super) fn is_zero(derived: &u16) -> bool {
    *derived == 0
}

impl TrackRef {
    /// Track `id` of mkvmerge file `source`
    pub const fn new(source: usize, id: u64) -> TrackRef {
        TrackRef {
            source,
            id,
            derived: 0,
        }
    }

    /// Track `id` of the input
    pub const fn input(id: u64) -> TrackRef {
        TrackRef::new(0, id)
    }

    /// The `n`th track derived from this track, counted from 1
    pub const fn nth_derived(self, n: u16) -> TrackRef {
        TrackRef { derived: n, ..self }
    }

    /// The source track of a derived track. `1.1` gives `1`, and `1`
    /// gives itself
    pub const fn base(self) -> TrackRef {
        TrackRef { derived: 0, ..self }
    }

    /// Whether the track is made from a source track rather than read
    /// from a file
    pub const fn is_derived(self) -> bool {
        self.derived != 0
    }

    /// The letter an extra's tracks carry: `A` for the first, `Z` the
    /// 26th, `AA` the 27th; the input's carry none
    pub fn source_label(source: usize) -> String {
        let mut label = Vec::new();
        let mut n = source;
        while n > 0 {
            n -= 1;
            label.push(b'A' + (n % 26) as u8);
            n /= 26;
        }
        label.reverse();

        String::from_utf8(label).expect("ASCII letters")
    }
}

/// `1` for the input's track 1, `B1` for the second extra's, and `1.2`
/// for the second track derived from the input's track 1
impl std::fmt::Display for TrackRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", TrackRef::source_label(self.source), self.id)?;
        if self.is_derived() {
            write!(f, ".{}", self.derived)?;
        }

        Ok(())
    }
}

/// Not `3`, `A0` or `3.1`
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "`{0}` is not a track id: `3` is the input's track 3, `A0` track 0 of the first added file, `3.1` the first track derived from 3"
)]
pub struct InvalidTrackRef(pub String);

/// Parses what `Display` writes; `a0` reads as `A0`, and `#3` as `3`, the
/// way a listing writes a track. A derived track has one spelling. `1.0`,
/// `1.01` and `01.1` are refused
impl std::str::FromStr for TrackRef {
    type Err = InvalidTrackRef;

    fn from_str(written: &str) -> Result<TrackRef, InvalidTrackRef> {
        let invalid = || InvalidTrackRef(written.to_owned());
        let s = written.strip_prefix('#').unwrap_or(written);
        let (source_track, derived_number) = match s.split_once('.') {
            Some((source_track, number)) => (source_track, Some(number)),
            None => (s, None),
        };
        let digits = source_track.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        let letters = &source_track[..source_track.len() - digits.len()];

        let id = digits.parse().map_err(|_| invalid())?;
        let source = letters.bytes().try_fold(0usize, |n, b| {
            let letter = usize::from(b.to_ascii_uppercase() - b'A') + 1;
            n.checked_mul(26)?.checked_add(letter)
        });
        let derived = match derived_number {
            None => 0,
            Some(number) => {
                if !is_plain_number(digits) || !is_plain_number(number) {
                    return Err(invalid());
                }

                // a derived number of 0 is refused, because the track
                // itself is written without one
                number
                    .parse()
                    .ok()
                    .filter(|n| *n != 0)
                    .ok_or_else(invalid)?
            }
        };

        Ok(TrackRef {
            source: source.ok_or_else(invalid)?,
            id,
            derived,
        })
    }
}

/// Whether `digits` is a number as `Display` writes it. Such a number has
/// only digits and no leading zero
fn is_plain_number(digits: &str) -> bool {
    let only_digits = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());

    only_digits && (digits == "0" || !digits.starts_with('0'))
}

/// Debug reads as Display: one token per track in snapshots and assertions
impl std::fmt::Debug for TrackRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// The per-track flags a selection can set, one mkvmerge option each
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum TrackFlag {
    Default,
    Forced,
    HearingImpaired,
    VisualImpaired,
    Commentary,
    Original,
    TextDescriptions,
}

impl TrackFlag {
    pub const ALL: [TrackFlag; 7] = [
        TrackFlag::Default,
        TrackFlag::Forced,
        TrackFlag::HearingImpaired,
        TrackFlag::VisualImpaired,
        TrackFlag::Commentary,
        TrackFlag::Original,
        TrackFlag::TextDescriptions,
    ];

    /// The flag as the probe saw it on a track
    pub fn of(self, c: &TrackCommon) -> bool {
        match self {
            TrackFlag::Default => c.default,
            TrackFlag::Forced => c.forced,
            TrackFlag::HearingImpaired => c.hearing_impaired,
            TrackFlag::VisualImpaired => c.visual_impaired,
            TrackFlag::Commentary => c.commentary,
            TrackFlag::Original => c.original,
            TrackFlag::TextDescriptions => c.text_descriptions,
        }
    }
}

/// The flag of a track's entry that the selection's flag sets
impl From<TrackFlag> for crate::matroska::TrackFlag {
    fn from(flag: TrackFlag) -> crate::matroska::TrackFlag {
        use crate::matroska::TrackFlag as Entry;

        match flag {
            TrackFlag::Default => Entry::Default,
            TrackFlag::Forced => Entry::Forced,
            TrackFlag::HearingImpaired => Entry::HearingImpaired,
            TrackFlag::VisualImpaired => Entry::VisualImpaired,
            TrackFlag::Commentary => Entry::Commentary,
            TrackFlag::Original => Entry::Original,
            TrackFlag::TextDescriptions => Entry::TextDescriptions,
        }
    }
}

/// The selection's flag that sets the flag of a track's entry
impl From<crate::matroska::TrackFlag> for TrackFlag {
    fn from(flag: crate::matroska::TrackFlag) -> TrackFlag {
        use crate::matroska::TrackFlag as Entry;

        match flag {
            Entry::Default => TrackFlag::Default,
            Entry::Forced => TrackFlag::Forced,
            Entry::HearingImpaired => TrackFlag::HearingImpaired,
            Entry::VisualImpaired => TrackFlag::VisualImpaired,
            Entry::Commentary => TrackFlag::Commentary,
            Entry::Original => TrackFlag::Original,
            Entry::TextDescriptions => TrackFlag::TextDescriptions,
        }
    }
}

/// The names the CLI's probe table, the CHANGES lines and the details view
/// print
impl std::fmt::Display for TrackFlag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TrackFlag::Default => "default",
            TrackFlag::Forced => "forced",
            TrackFlag::HearingImpaired => "SDH",
            TrackFlag::VisualImpaired => "visual impaired",
            TrackFlag::Commentary => "commentary",
            TrackFlag::Original => "original",
            TrackFlag::TextDescriptions => "text descriptions",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_ref_reads_as_the_cli_writes_it() {
        assert_eq!(TrackRef::input(3), TrackRef::new(0, 3));
        assert_eq!(TrackRef::input(3).to_string(), "3");
        assert_eq!(TrackRef::new(2, 1).to_string(), "B1");
        assert_eq!(TrackRef::new(27, 0).to_string(), "AA0");
        for text in ["3", "B1", "Z4", "AA0"] {
            assert_eq!(text.parse::<TrackRef>().unwrap().to_string(), text);
        }
        assert_eq!("a0".parse(), Ok(TrackRef::new(1, 0)), "either case");
        assert_eq!(
            "#3".parse(),
            Ok(TrackRef::input(3)),
            "as a listing writes it"
        );
        for bad in ["", "A", "0A", "1:0", "x", "#", "##3"] {
            assert!(bad.parse::<TrackRef>().is_err(), "{bad}");
        }
        // source order: every input track before any extra's
        assert!(TrackRef::input(5) < TrackRef::new(1, 0));
    }

    #[test]
    fn a_derived_track_is_named_by_its_source_track_and_a_number() {
        let first = TrackRef::input(1).nth_derived(1);
        assert_eq!(first.to_string(), "1.1");
        assert_eq!(TrackRef::new(1, 0).nth_derived(2).to_string(), "A0.2");
        assert_eq!(first.base(), TrackRef::input(1));
        assert_eq!(TrackRef::input(1).base(), TrackRef::input(1));
        assert!(first.is_derived());
        assert!(!TrackRef::input(1).is_derived());

        for text in ["1.1", "0.1", "A0.2", "B12.10", "3.65535"] {
            assert_eq!(text.parse::<TrackRef>().unwrap().to_string(), text);
        }
        assert_eq!("a0.2".parse(), Ok(TrackRef::new(1, 0).nth_derived(2)));
        for bad in [
            "1.0", "1.01", "01.1", "1.", ".1", "1.1.1", "1.+1", "1.x", "1.65536", "A.1",
        ] {
            assert!(bad.parse::<TrackRef>().is_err(), "{bad}");
        }

        // a derived track sorts right after its source track
        let second = TrackRef::input(1).nth_derived(2);
        assert!(TrackRef::input(1) < first);
        assert!(first < second);
        assert!(second < TrackRef::input(2));
    }

    #[test]
    fn the_json_of_a_track_leaves_the_derived_number_out_at_0() {
        let json = |track: TrackRef| serde_json::to_string(&track).unwrap();
        assert_eq!(json(TrackRef::input(1)), r#"{"source":0,"id":1}"#);
        assert_eq!(
            json(TrackRef::input(1).nth_derived(2)),
            r#"{"source":0,"id":1,"derived":2}"#
        );

        let read = |json: &str| serde_json::from_str::<TrackRef>(json).unwrap();
        assert_eq!(read(r#"{"source":1,"id":0}"#), TrackRef::new(1, 0));
        assert_eq!(
            read(r#"{"source":1,"id":0,"derived":1}"#),
            TrackRef::new(1, 0).nth_derived(1)
        );
    }

    #[test]
    fn each_flag_sets_the_entry_flag_of_its_name_and_the_other_way() {
        use crate::matroska::TrackFlag as Entry;

        let entry_flags = [
            Entry::Default,
            Entry::Forced,
            Entry::HearingImpaired,
            Entry::VisualImpaired,
            Entry::Commentary,
            Entry::Original,
            Entry::TextDescriptions,
        ];
        assert_eq!(TrackFlag::ALL.map(Entry::from), entry_flags);
        assert_eq!(entry_flags.map(TrackFlag::from), TrackFlag::ALL);
    }
}
