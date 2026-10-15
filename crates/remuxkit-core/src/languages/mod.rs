mod table;

pub use table::ALL;

/// A language a track can be tagged with
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Language {
    /// The BCP 47 tag mkvmerge writes to LanguageIETF
    pub tag: &'static str,
    /// The name people search by, e.g. "German"
    pub name: &'static str,
    /// The ISO 639-2/3 codes older files carry in their Language element
    iso2: &'static str,
    /// The ISO 639-3 code, which is the same as iso2 for most languages
    iso3: &'static str,
}

/// The language behind an ISO 639 code of any length, or a BCP 47 tag's
/// primary subtag; case does not matter
pub fn find(code: &str) -> Option<&'static Language> {
    ALL.iter().find(|l| {
        [l.tag, l.iso2, l.iso3]
            .iter()
            .any(|c| c.eq_ignore_ascii_case(code))
    })
}

/// The tag for an ISO 639 code of any length, so tracks tagged `eng`
/// (no LanguageIETF element) read the same as ones tagged `en`
pub fn tag_for(code: &str) -> &str {
    find(code).map_or(code, |l| l.tag)
}

/// Whether two tags name the same language: `ger`, `deu`, `de` and `DE`
/// all agree, `de` and `de-AT` do not. mkvmerge normalizes case ("en-us"
/// comes back as "en-US"), so case never counts
pub fn is_same(a: &str, b: &str) -> bool {
    tag_for(a).eq_ignore_ascii_case(tag_for(b))
}

/// Whether `tag` is a BCP 47 tag mkvmerge takes. A two-letter primary
/// subtag must be an ISO 639-1 code. The table holds no three-letter
/// codes, so a three-letter primary subtag is checked for its form alone.
/// So are the subtags after it
pub fn is_valid_tag(tag: &str) -> bool {
    let mut subtags = tag.split('-');
    let primary = subtags.next().unwrap_or_default();
    let known = match primary.len() {
        2 => ALL.iter().any(|l| l.tag.eq_ignore_ascii_case(primary)),
        3 => primary.chars().all(|c| c.is_ascii_alphabetic()),
        _ => false,
    };

    known
        && subtags
            .all(|s| (1..=8).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_mkvmerge_takes() {
        for tag in [
            "en",
            "EN",
            "en-US",
            "es-419",
            "zh-Hant-HK",
            "sr-Latn",
            "khk-Cyrl",
            "und",
            "ger",
        ] {
            assert!(is_valid_tag(tag), "{tag}");
        }
        for tag in [
            "",
            "xx",
            "english",
            "fr_CA",
            "en-",
            "-en",
            "i-klingon",
            "en--US",
            "e",
        ] {
            assert!(!is_valid_tag(tag), "{tag}");
        }
    }

    #[test]
    fn iso_codes_normalise_to_the_tag() {
        assert_eq!(tag_for("eng"), "en");
        assert_eq!(tag_for("ger"), "de");
        assert_eq!(tag_for("deu"), "de", "terminology code too");
        assert_eq!(tag_for("ENG"), "en", "case does not matter");
        assert_eq!(tag_for("und"), "und");
        assert_eq!(tag_for("xyz"), "xyz", "unknown passes through");
        assert_eq!(tag_for("en-US"), "en-US", "subtags pass through");
    }

    #[test]
    fn same_language_across_forms() {
        for (a, b) in [
            ("ger", "de"),
            ("deu", "ger"),
            ("de", "DE"),
            ("en-us", "en-US"),
            ("und", "und"),
            ("xyz", "XYZ"),
        ] {
            assert!(is_same(a, b) && is_same(b, a), "{a} vs {b}");
        }

        for (a, b) in [
            ("de", "de-AT"),
            ("en", "en-US"),
            ("eng", "ger"),
            ("xyz", "abc"),
        ] {
            assert!(!is_same(a, b) && !is_same(b, a), "{a} vs {b}");
        }
    }
}
