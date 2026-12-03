mod subtag_registry;
mod table;
mod tag;

pub use table::ALL;
pub use tag::{LanguageTag, TagError};

/// A language a track can be tagged with
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Language {
    /// The BCP 47 tag mkvmerge writes to LanguageIETF
    pub tag: &'static str,
    /// The name people search by, e.g. "German"
    pub name: &'static str,
    /// The ISO 639-2/B code a Language element carries. Empty for a language
    /// ISO 639-2 leaves out
    iso2: &'static str,
    /// The ISO 639-2/T or ISO 639-3 code, which is the same as iso2 for most
    /// languages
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
/// comes back as "en-US"), so case never counts. It also writes a tag in
/// its canonical form, so `deu-DE` and `de-DE` agree too
pub fn is_same(a: &str, b: &str) -> bool {
    canonical(a).eq_ignore_ascii_case(&canonical(b))
}

/// `tag` in its canonical form, or as given when it does not parse
pub fn canonical(tag: &str) -> String {
    LanguageTag::parse(tag).map_or_else(|_| tag.to_owned(), |t| t.to_string())
}

/// `code`, an ISO 639 code of any length, as a Matroska Language holds it
/// and as a LanguageBCP47 does: the code of ISO 639-2 in its bibliographic
/// form, and the tag of RFC 5646 (RFC 9559, 5.1.4.1.19 and 5.1.4.1.20).
/// German is `ger` and `de`, whether `code` says `ger` or `deu`. A code
/// that names no language stands in both as it is
pub(crate) fn matroska_forms(code: &str) -> (String, String) {
    matroska_forms_of_a_language(code).unwrap_or_else(|| (code.to_owned(), code.to_owned()))
}

/// `code`, an ISO 639 code of any length, as a Matroska Language holds it
/// and as a LanguageBCP47 does. `None` for a code that names no language
pub(crate) fn matroska_forms_of_a_language(code: &str) -> Option<(String, String)> {
    let tag = LanguageTag::parse(tag_for(code)).ok()?;

    Some((tag.legacy_code().to_owned(), tag.to_string()))
}

/// Whether `tag` is one BCP 47 registered whole, such as `i-klingon`. Case
/// does not matter
pub fn is_grandfathered(tag: &str) -> bool {
    (subtag_registry::GRANDFATHERED.iter())
        .any(|(registered, _)| registered.eq_ignore_ascii_case(tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_read_as_mkvmerge_writes_them() {
        assert_eq!(canonical("deu-DE"), "de-DE");
        assert_eq!(canonical("zh-yue"), "yue");
        assert_eq!(canonical("zh-cmn-Hans"), "cmn-Hans");
        assert_eq!(canonical("iw"), "he");
        assert_eq!(canonical("es-419"), "es-419");
        assert_eq!(canonical("x-abc"), "x-abc", "private use");
        assert_eq!(canonical("zh-min-nan"), "nan");
        assert_eq!(canonical("xyz"), "xyz", "no language passes through");
        assert!(is_same("fre-CA", "fr-CA"));
        assert!(is_same("sgn-ase", "ase"));
        assert!(is_same("qbp", "pt-BR"));
    }

    #[test]
    fn iso_codes_normalise_to_the_tag() {
        assert_eq!(tag_for("eng"), "en");
        assert_eq!(tag_for("ger"), "de");
        assert_eq!(tag_for("deu"), "de", "terminology code too");
        assert_eq!(tag_for("ENG"), "en", "case does not matter");
        assert_eq!(tag_for("und"), "und");
        assert_eq!(tag_for("haw"), "haw", "ISO 639-2 without a twin");
        assert_eq!(tag_for("hbs"), "sh", "ISO 639-3 with a twin");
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

    #[test]
    fn the_table_holds_iso_639_2() {
        assert_eq!(find("haw").map(|l| l.iso2), Some("haw"));
        assert_eq!(find("gsw").map(|l| l.iso2), Some("gsw"));
        assert_eq!(find("de").map(|l| l.iso2), Some("ger"));
        assert_eq!(find("sh").map(|l| l.iso2), Some(""), "ISO 639-1 only");
        assert!(find("cmn").is_none(), "ISO 639-3 only");
        assert!(find("qaa").is_none(), "the range for local use");
        assert_eq!(ALL[0].tag, "und");
    }
}
