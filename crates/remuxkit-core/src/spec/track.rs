use crate::probe::TrackCommon;

/// How everything outside the spec names a track
#[derive(
    Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct TrackRef {
    /// 0 = the input, n = `extras[n-1]`
    pub source: usize,
    pub id: u64,
}

impl TrackRef {
    /// Track `id` of the input
    pub const fn input(id: u64) -> TrackRef {
        TrackRef { source: 0, id }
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

/// `1` for the input's track 1, `B1` for the second extra's
impl std::fmt::Display for TrackRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", TrackRef::source_label(self.source), self.id)
    }
}

/// Not `3` or `A0`
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("`{0}` is not a track. Eg. id: `3` is the input's track 3, `A0` the first extra's track 0")]
pub struct InvalidTrackRef(pub String);

/// Parses what `Display` writes; `a0` reads as `A0`
impl std::str::FromStr for TrackRef {
    type Err = InvalidTrackRef;

    fn from_str(s: &str) -> Result<TrackRef, InvalidTrackRef> {
        let invalid = || InvalidTrackRef(s.to_owned());
        let digits = s.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        let letters = &s[..s.len() - digits.len()];

        let id = digits.parse().map_err(|_| invalid())?;
        let source = letters.bytes().try_fold(0usize, |n, b| {
            let letter = usize::from(b.to_ascii_uppercase() - b'A') + 1;
            n.checked_mul(26)?.checked_add(letter)
        });

        Ok(TrackRef {
            source: source.ok_or_else(invalid)?,
            id,
        })
    }
}

/// Debug reads as Display: one token per track in snapshots and assertions
impl std::fmt::Debug for TrackRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// The per-track flags a selection can set, one mkvmerge option each
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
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

/// Short kebab-case names, as the CLI prints and accepts them
impl std::fmt::Display for TrackFlag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TrackFlag::Default => "default",
            TrackFlag::Forced => "forced",
            TrackFlag::HearingImpaired => "sdh",
            TrackFlag::VisualImpaired => "visual-impaired",
            TrackFlag::Commentary => "commentary",
            TrackFlag::Original => "original",
            TrackFlag::TextDescriptions => "text-descriptions",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_ref_reads_as_the_cli_writes_it() {
        assert_eq!(TrackRef::input(3), TrackRef { source: 0, id: 3 });
        assert_eq!(TrackRef::input(3).to_string(), "3");
        assert_eq!(TrackRef { source: 2, id: 1 }.to_string(), "B1");
        assert_eq!(TrackRef { source: 27, id: 0 }.to_string(), "AA0");
        for text in ["3", "B1", "Z4", "AA0"] {
            assert_eq!(text.parse::<TrackRef>().unwrap().to_string(), text);
        }
        assert_eq!(
            "a0".parse(),
            Ok(TrackRef { source: 1, id: 0 }),
            "either case"
        );
        for bad in ["", "A", "0A", "1:0", "x"] {
            assert!(bad.parse::<TrackRef>().is_err(), "{bad}");
        }
        // source order: every input track before any extra's
        assert!(TrackRef::input(5) < TrackRef { source: 1, id: 0 });
    }
}
